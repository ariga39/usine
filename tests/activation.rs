use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use usine::{DATABASE_FILE_NAME, Error, RepositoryRegistration, Store, TaskContract};

const FAKE_HC: &str = r#"#!/usr/bin/env python3
import json, os, signal, subprocess, sys, time

state = os.environ["FAKE_HC_STATE"]
os.makedirs(state, exist_ok=True)

def path(name):
    return os.path.join(state, name + ".json")

def load(name):
    with open(path(name)) as handle:
        return json.load(handle)

def save(record):
    with open(path(record["name"]), "w") as handle:
        json.dump(record, handle)

def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False

args = sys.argv[1:]
if not args:
    sys.exit(2)
command = args[0]

if command == "run":
    name = None
    labels = {}
    cwd = None
    argv = []
    i = 1
    while i < len(args):
        argument = args[i]
        if argument == "--name":
            name = args[i + 1]
            i += 2
        elif argument == "--label":
            key, value = args[i + 1].split("=", 1)
            labels[key] = value
            i += 2
        elif argument == "--cwd":
            cwd = args[i + 1]
            i += 2
        elif argument in ("--bg", "--json", "--no-parent", "--no-notify"):
            i += 1
        elif argument == "--":
            argv = args[i + 1:]
            break
        else:
            argv = args[i:]
            break
    if not name or not argv:
        sys.exit(2)
    log = os.environ.get("FAKE_HC_LOG")
    if log:
        with open(log, "w") as handle:
            json.dump({"name": name, "argv": argv, "cwd": cwd}, handle)
    process = subprocess.Popen(
        argv,
        cwd=cwd,
        env=os.environ,
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    record = {
        "name": name,
        "labels": labels,
        "pid": process.pid,
        "state": "live",
        "exit_code": None,
        "reason": None,
        "argv": argv,
        "cwd": cwd,
    }
    save(record)
    if os.environ.get("FAKE_HC_RUN_AMBIGUOUS"):
        sys.stderr.write(json.dumps({"error": {"kind": "transport", "message": "uncertain"}}))
        sys.exit(1)
    print(json.dumps(record))
    sys.exit(0)

if command == "get":
    name = args[1]
    if not os.path.exists(path(name)):
        sys.stderr.write(json.dumps({"error": {"kind": "not_found", "message": "missing"}}))
        sys.exit(3)
    if os.environ.get("FAKE_HC_GET_TRANSPORT"):
        sys.stderr.write(json.dumps({"error": {"kind": "transport", "message": "unavailable"}}))
        sys.exit(3)
    if os.environ.get("FAKE_HC_GET_INVALID"):
        print("not-json")
        sys.exit(0)
    record = load(name)
    if record["state"] == "live" and not alive(record["pid"]):
        record["state"] = "finished"
        save(record)
    if os.environ.get("FAKE_HC_GET_FOREIGN"):
        record["labels"] = {"usine": "1"}
    print(json.dumps(record))
    sys.exit(0)

if command == "kill":
    name = args[1]
    if os.path.exists(path(name)):
        record = load(name)
        if record["state"] == "live":
            try:
                os.killpg(record["pid"], signal.SIGTERM)
            except OSError:
                pass
            time.sleep(0.05)
            try:
                os.killpg(record["pid"], signal.SIGKILL)
            except OSError:
                pass
        record["state"] = "finished"
        record["reason"] = "killed"
        save(record)
    sys.exit(0)

if command == "rm":
    try:
        os.remove(path(args[1]))
    except FileNotFoundError:
        pass
    sys.exit(0)

if command == "ls":
    labels = {}
    if "--label" in args:
        i = args.index("--label")
        while i < len(args) and args[i] == "--label":
            key, value = args[i + 1].split("=", 1)
            labels[key] = value
            i += 2
    terminals = []
    for name in os.listdir(state):
        if not name.endswith(".json"):
            continue
        record = load(name[:-5])
        if all(record.get("labels", {}).get(k) == v for k, v in labels.items()):
            terminals.append(record)
    print(json.dumps({"terminals": terminals}))
    sys.exit(0)

sys.exit(2)
"#;

const SHELL_SHEBANG: &str = "#!/bin/sh\n";

const CODEX_HELP: &str = r#"if [ "$1" = "exec" ] && [ "$2" = "--help" ]; then
  echo "  -s, --sandbox <SANDBOX_MODE> [possible values: read-only, workspace-write, danger-full-access]"
  exit 0
fi
"#;

struct Fixture {
    _temporary: TempDir,
    root: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    hc_state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let root = temporary.path().to_path_buf();
        let state = root.join("state");
        let bin = root.join("bin");
        let hc_state = root.join("hc");
        fs::create_dir_all(&bin).expect("bin directory");
        fs::create_dir_all(&hc_state).expect("hc state directory");
        write_executable(&bin.join("hc"), FAKE_HC);
        Self {
            _temporary: temporary,
            root,
            state,
            bin,
            hc_state,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn text(&self, path: &Path) -> String {
        path.to_str().expect("UTF-8 test path").to_owned()
    }

    fn canonical_text(&self, path: &Path) -> String {
        self.text(&fs::canonicalize(path).expect("canonical test path"))
    }

    fn command(&self) -> Command {
        let path = env::var("PATH").unwrap_or_default();
        let mut command = Command::new(env!("CARGO_BIN_EXE_usine"));
        command
            .env("PATH", format!("{}:{path}", self.bin.display()))
            .env("FAKE_HC_STATE", &self.hc_state)
            .env("FAKE_HC_LOG", self.path("hc-launch.json"))
            .env("GITHUB_TOKEN", "AUTH_MARKER")
            .env("GH_TOKEN", "AUTH_MARKER")
            .env("OPENAI_API_KEY", "AUTH_MARKER")
            .env("ANTHROPIC_API_KEY", "AUTH_MARKER");
        command
    }

    fn usine(&self, arguments: &[&str]) -> Output {
        self.command()
            .arg("--state-dir")
            .arg(&self.state)
            .args(arguments)
            .output()
            .expect("run usine")
    }

    fn usine_with_env(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
        let mut command = self.command();
        command.arg("--state-dir").arg(&self.state).args(arguments);
        for (key, value) in environment {
            command.env(key, value);
        }
        command.output().expect("run usine")
    }

    fn usine_with_home(&self, arguments: &[&str], home: &Path) -> Output {
        self.command()
            .env("HOME", home)
            .env_remove("RUSTUP_HOME")
            .arg("--state-dir")
            .arg(&self.state)
            .args(arguments)
            .output()
            .expect("run usine")
    }

    fn usine_relative(&self, arguments: &[&str], state: &str) -> Output {
        self.command()
            .current_dir(&self.root)
            .arg("--state-dir")
            .arg(state)
            .args(arguments)
            .output()
            .expect("run usine")
    }

    fn repository(&self) -> (PathBuf, String) {
        let path = self.path("repository");
        fs::create_dir_all(&path).expect("repository directory");
        git(&path, &["init", "-q"]);
        fs::write(path.join("README.md"), "fixture\n").expect("fixture file");
        git(&path, &["add", "."]);
        git(
            &path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine-test@example.invalid",
                "commit",
                "-q",
                "-m",
                "fixture",
            ],
        );
        let head = git_text(&path, &["rev-parse", "HEAD"]);
        (path, head)
    }

    fn register(&self, repository: &Path) -> Value {
        let registration = self.json(
            "repository.json",
            &json!({"id": "repo-main", "path": self.text(repository)}),
        );
        success(self.usine(&["repository", "register", &registration]))
    }

    fn task(&self, id: &str, base_sha: &str, acceptance: Value) -> String {
        self.json(
            &format!("{id}.json"),
            &json!({
                "id": id,
                "repositoryId": "repo-main",
                "baseSha": base_sha,
                "instructions": "Implement the accepted behavior.",
                "acceptance": acceptance,
            }),
        )
    }

    fn configure(&self, project: &str, acceptance: &[&str]) -> Value {
        let checks = self.json(
            "checks.json",
            &json!({
                "projectCheck": {"command": project, "timeoutSeconds": 30},
                "acceptanceChecks": acceptance
                    .iter()
                    .map(|command| json!({"command": command, "timeoutSeconds": 30}))
                    .collect::<Vec<_>>(),
            }),
        );
        success(self.usine(&["repository", "configure-checks", "repo-main", &checks]))
    }

    fn json(&self, name: &str, value: &Value) -> String {
        let path = self.path(name);
        fs::write(
            &path,
            serde_json::to_vec_pretty(value).expect("JSON fixture"),
        )
        .expect("JSON fixture file");
        self.text(&path)
    }

    fn launcher(&self, value: &Value) -> String {
        self.json("launcher.json", value)
    }

    fn codex(&self, body: &str) {
        write_executable(
            &self.bin.join("codex"),
            &format!("{SHELL_SHEBANG}{CODEX_HELP}{body}"),
        );
    }

    fn raw_codex(&self, contents: &str) {
        write_executable(
            &self.bin.join("codex"),
            &format!("{SHELL_SHEBANG}{contents}"),
        );
    }

    fn activate(&self, task_id: &str, launcher: Option<&str>) -> Output {
        let mut arguments = vec!["task", "activate", task_id];
        if let Some(launcher) = launcher {
            arguments.push("--launcher");
            arguments.push(launcher);
        }
        self.usine(&arguments)
    }

    fn hc_records(&self) -> Vec<PathBuf> {
        let mut records = fs::read_dir(&self.hc_state)
            .expect("hc state")
            .map(|entry| entry.expect("hc entry").path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect::<Vec<_>>();
        records.sort();
        records
    }

    fn preload_terminal(&self, name: &str, labels: Value) {
        fs::write(
            self.hc_state.join(format!("{name}.json")),
            serde_json::to_vec(&json!({
                "name": name,
                "labels": labels,
                "pid": 999_999,
                "state": "finished",
                "exit_code": 0,
                "reason": "exited",
            }))
            .expect("terminal JSON"),
        )
        .expect("terminal fixture");
    }

    fn worktrees(&self, repository: &Path) -> Vec<String> {
        git_text(repository, &["worktree", "list", "--porcelain"])
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(str::to_owned)
            .collect()
    }

    fn candidate(&self, repository: &Path, sha: &str) -> String {
        git_text(
            repository,
            &["rev-parse", &format!("refs/usine/candidates/{sha}")],
        )
    }

    fn find_file(&self, name: &str) -> Option<PathBuf> {
        let mut pending = vec![self.state.clone()];
        while let Some(directory) = pending.pop() {
            let entries = fs::read_dir(directory).ok()?;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.file_name().and_then(|value| value.to_str()) == Some(name) {
                    return Some(path);
                }
            }
        }
        None
    }
}

fn write_executable(path: &Path, contents: &str) {
    assert!(
        contents.starts_with("#!"),
        "fixture executable must start with a shebang: {}",
        path.display()
    );
    fs::write(path, contents).expect("script");
    let mut permissions = fs::metadata(path).expect("script metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("script permissions");
}

fn git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_text(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git UTF-8")
        .trim()
        .to_owned()
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "usine failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

fn failure(output: Output) -> String {
    assert!(
        !output.status.success(),
        "usine unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn task_activation(fixture: &Fixture, task_id: &str) -> Value {
    success(fixture.usine(&["task", "activation", task_id]))
}

#[test]
fn activates_a_sandboxed_writer_and_records_host_checks() {
    let fixture = Fixture::new();
    fixture.codex(
        r#"cd "$cd_path"
printf 'worker output\n' > worker.txt
git add worker.txt
git commit -q -m 'worker commit'
"#,
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &["printf acceptance"]);
    let task = fixture.task("task-valid", &base, json!(["Ship it."]));

    let activation = success(fixture.usine(&["task", "submit", &task]));
    assert_eq!(activation["baseSha"].as_str(), Some(base.as_str()));

    let activation = success(fixture.activate("task-valid", None));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    let candidate = activation["candidateSha"].as_str().expect("candidate");
    assert_ne!(candidate, base);
    assert_eq!(fixture.candidate(&repository, candidate), candidate);

    let checks = activation["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["kind"].as_str(), Some("project"));
    assert_eq!(checks[0]["command"].as_str(), Some("printf project"));
    assert_eq!(checks[0]["exitCode"].as_i64(), Some(0));
    assert_eq!(checks[0]["stdout"].as_str(), Some("project"));
    assert_eq!(checks[1]["kind"].as_str(), Some("acceptance"));
    assert_eq!(checks[1]["stdout"].as_str(), Some("acceptance"));
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
    assert_eq!(
        task_activation(&fixture, "task-valid")["candidateSha"].as_str(),
        Some(candidate)
    );
}

#[test]
fn rejects_an_empty_run_without_freezing_a_candidate() {
    let fixture = Fixture::new();
    fixture.codex("cd \"$cd_path\"\nexit 0\n");
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-empty", &base, json!([])),
    ]);

    let activation = success(fixture.activate("task-empty", None));
    assert_eq!(activation["state"].as_str(), Some("failed"));
    assert!(activation.get("candidateSha").is_none());
    assert!(
        activation["failure"]
            .as_str()
            .is_some_and(|failure| failure.contains("no new commit")),
        "{activation}"
    );
    assert_eq!(activation["checks"], json!([]));
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
}

#[test]
fn rejects_invalid_launcher_configuration_before_creating_a_worktree() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-launcher", &base, json!([])),
    ]);

    let invalid = fixture.launcher(&json!({"kind": "not-codex"}));
    let error = failure(fixture.activate("task-launcher", Some(&invalid)));
    assert!(error.contains("not supported"), "{error}");
    assert!(!fixture.state.join("activations").exists());
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );

    fixture.raw_codex("if [ \"$1\" = \"exec\" ] && [ \"$2\" = \"--help\" ]; then echo 'possible values: read-only danger-full-access'; exit 0; fi\nexit 1\n");
    let valid = fixture.launcher(&json!({"kind": "codex"}));
    let error = failure(fixture.activate("task-launcher", Some(&valid)));
    assert!(error.contains("workspace-write"), "{error}");
    assert!(!fixture.state.join("activations").exists());
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());

    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let activation = success(fixture.activate("task-launcher", Some(&valid)));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
}

#[test]
fn keeps_forge_configuration_and_credentials_out_of_worker_and_host_checks() {
    let fixture = Fixture::new();
    fixture.codex(
        r#"cd "$cd_path"
env | sort > "$TMPDIR/worker-env.txt"
printf 'worker output\n' > worker.txt
git add worker.txt
git commit -q -m 'worker commit'
"#,
    );
    let (repository, base) = fixture.repository();
    git(
        &repository,
        &[
            "config",
            "credential.helper",
            "!f() { echo AUTH_MARKER; }; f",
        ],
    );
    fixture.register(&repository);
    fixture.configure(
        "printf 'helper=%s\\n' \"$(git config --get credential.helper || true)\"; env | sort",
        &[],
    );
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-credentials", &base, json!([])),
    ]);

    let error = failure(fixture.activate("task-credentials", None));
    assert!(
        error.contains("Forge authentication configuration"),
        "{error}"
    );
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert!(!fixture.state.join("activations").exists());

    git(&repository, &["config", "--unset", "credential.helper"]);
    let activation = success(fixture.activate("task-credentials", None));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    let check_output = activation["checks"][0]["stdout"]
        .as_str()
        .expect("check output");
    assert!(!check_output.contains("AUTH_MARKER"), "{check_output}");
    assert!(!check_output.contains("GITHUB_TOKEN"), "{check_output}");
    assert!(check_output.contains("helper=\n"), "{check_output}");

    let worker_environment = fixture
        .find_file("worker-env.txt")
        .expect("worker environment");
    let worker_environment = fs::read_to_string(worker_environment).expect("worker environment");
    assert!(
        !worker_environment.contains("AUTH_MARKER"),
        "{worker_environment}"
    );
    assert!(
        !worker_environment.contains("GITHUB_TOKEN"),
        "{worker_environment}"
    );
    assert!(
        !worker_environment.contains("credential.helper"),
        "{worker_environment}"
    );
    assert!(worker_environment.contains("GIT_CONFIG_GLOBAL=/dev/null"));

    let launch = fs::read_to_string(fixture.path("hc-launch.json")).expect("hc launch");
    assert!(!launch.contains("AUTH_MARKER"), "{launch}");
    assert!(!launch.contains("OPENAI_API_KEY"), "{launch}");
    assert!(!launch.contains("ANTHROPIC_API_KEY"), "{launch}");
    assert!(launch.contains("workspace-write"), "{launch}");
}

#[test]
fn rejects_authenticated_url_configuration_without_echoing_the_secret() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    git(
        &repository,
        &[
            "config",
            "url.https://AUTH_MARKER@example.invalid/.insteadOf",
            "https://example.invalid/",
        ],
    );
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-url-credentials", &base, json!([])),
    ]);

    let error = failure(fixture.activate("task-url-credentials", None));
    assert!(
        error.contains("Forge authentication configuration"),
        "{error}"
    );
    assert!(!error.contains("AUTH_MARKER"), "{error}");
    assert!(!error.contains("example.invalid"), "{error}");
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert!(!fixture.state.join("activations").exists());
}

#[test]
fn updated_repository_checks_apply_to_future_tasks_without_rewriting_results() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf first", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-first", &base, json!([])),
    ]);
    let first = success(fixture.activate("task-first", None));
    assert_eq!(first["state"].as_str(), Some("accepted"));

    fixture.configure("printf second", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-second", &base, json!([])),
    ]);
    let second = success(fixture.activate("task-second", None));
    assert_eq!(second["state"].as_str(), Some("accepted"));
    assert_eq!(
        second["checks"][0]["command"].as_str(),
        Some("printf second")
    );
    assert_eq!(
        task_activation(&fixture, "task-first")["checks"][0]["command"].as_str(),
        Some("printf first")
    );
    let configured = success(fixture.usine(&["repository", "checks", "repo-main"]));
    assert_eq!(
        configured["projectCheck"]["command"].as_str(),
        Some("printf second")
    );
}

#[test]
fn keeps_a_preparation_service_alive_for_the_next_check_then_reclaims_it() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    let pid = fixture.path("service.pid");
    let log = fixture.path("service.log");
    fixture.configure(
        &format!(
            "(while true; do printf tick >> '{}'; sleep 0.05; done) & echo $! > '{}'; sleep 0.2",
            log.display(),
            pid.display()
        ),
        &[&format!("sleep 0.2; test -s '{}'", log.display())],
    );
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-service", &base, json!([])),
    ]);

    let activation = success(fixture.activate("task-service", None));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    let service = fs::read_to_string(&pid).expect("service pid");
    let service = service.trim();
    let alive = Command::new("/bin/kill")
        .arg("-0")
        .arg(service)
        .output()
        .expect("probe service");
    assert!(
        !alive.status.success(),
        "service {service} survived cleanup"
    );

    let size = fs::metadata(&log).expect("service log").len();
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::metadata(&log).expect("service log").len(),
        size,
        "service kept writing after cleanup"
    );
}

#[test]
fn allows_the_final_check_to_leave_tracked_changes() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf tracked >> README.md", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-final-change", &base, json!([])),
    ]);

    let activation = success(fixture.activate("task-final-change", None));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    let changes = activation["checks"][0]["trackedChanges"]
        .as_str()
        .expect("tracked changes");
    assert!(changes.contains("README.md"), "{activation}");
    assert_eq!(
        fixture.candidate(
            &repository,
            activation["candidateSha"].as_str().expect("candidate")
        ),
        activation["candidateSha"].as_str().expect("candidate")
    );
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
}

#[test]
fn rejects_tracked_changes_before_a_following_check() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf early >> README.md", &["printf acceptance"]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-input", &base, json!([])),
    ]);

    let activation = success(fixture.activate("task-input", None));
    assert_eq!(activation["state"].as_str(), Some("failed"), "{activation}");
    let checks = activation["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 1);
    assert!(
        activation["failure"]
            .as_str()
            .is_some_and(|failure| failure.contains("changed tracked files")),
        "{activation}"
    );
}

#[test]
fn times_out_and_reclaims_its_own_terminal() {
    let fixture = Fixture::new();
    fixture.codex("sleep 30\n");
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-timeout", &base, json!([])),
    ]);

    let launcher = fixture.launcher(&json!({"kind": "codex", "timeoutSeconds": 1}));
    let activation = success(fixture.activate("task-timeout", Some(&launcher)));
    assert_eq!(activation["state"].as_str(), Some("timed_out"));
    assert!(activation.get("candidateSha").is_none());
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
}

#[test]
fn cleans_only_the_terminal_owned_by_this_activation() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-owned", &base, json!([])),
    ]);
    fixture.preload_terminal(
        "external-terminal",
        json!({
            "usine": "1",
            "usine.owner": "fedcba9876543210",
            "usine.repository": "repo-main",
            "usine.task": "task-owned",
            "usine.activation": "999",
        }),
    );

    let activation = success(fixture.activate("task-owned", None));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    let records = fixture.hc_records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].file_name().and_then(|value| value.to_str()),
        Some("external-terminal.json")
    );
}

#[test]
fn stale_activation_cannot_release_a_newer_writer_lease() {
    let fixture = Fixture::new();
    let (repository, base) = fixture.repository();
    let mut store = Store::open(&fixture.state).expect("store");
    store
        .register_repository(&RepositoryRegistration {
            id: "repo-main".to_owned(),
            path: fixture.text(&repository),
            owner: None,
            name: None,
            base_branch: None,
        })
        .expect("repository");
    store
        .admit_task(&TaskContract {
            id: "task-first".to_owned(),
            repository_id: "repo-main".to_owned(),
            base_sha: base.clone(),
            instructions: "Implement.".to_owned(),
            acceptance: Vec::new(),
            authorization: Default::default(),
        })
        .expect("task");

    let first = store
        .create_activation("task-first", "repo-main", "owner", |id| {
            Ok::<_, Error>((
                format!("terminal-first-{id}"),
                format!("/tmp/first-{id}/worktree"),
                format!("/tmp/first-{id}/brief.md"),
            ))
        })
        .expect("first activation");
    let overlapping = store.create_activation("task-first", "repo-main", "owner", |id| {
        Ok::<_, Error>((
            format!("terminal-overlap-{id}"),
            format!("/tmp/overlap-{id}/worktree"),
            format!("/tmp/overlap-{id}/brief.md"),
        ))
    });
    assert!(matches!(overlapping, Err(Error::Conflict(_))));
    let cancelled = store
        .cancel_activation("task-first")
        .expect("cancel")
        .expect("active activation");
    assert!(store.complete_cancellation(cancelled.id).expect("teardown"));

    let second = store
        .create_activation("task-first", "repo-main", "owner", |id| {
            Ok::<_, Error>((
                format!("terminal-second-{id}"),
                format!("/tmp/second-{id}/worktree"),
                format!("/tmp/second-{id}/brief.md"),
            ))
        })
        .expect("second activation");
    assert!(
        !store
            .freeze_candidate(first.id, &base)
            .expect("stale freeze")
    );

    store
        .release_task_lease("task-first", first.id)
        .expect("stale release");
    let blocked = store.admit_task(&TaskContract {
        id: "task-second".to_owned(),
        repository_id: "repo-main".to_owned(),
        base_sha: base.clone(),
        instructions: "Implement.".to_owned(),
        acceptance: Vec::new(),
        authorization: Default::default(),
    });
    assert!(matches!(blocked, Err(Error::Conflict(_))));

    store
        .release_task_lease("task-first", second.id)
        .expect("release second");
    store
        .admit_task(&TaskContract {
            id: "task-second".to_owned(),
            repository_id: "repo-main".to_owned(),
            base_sha: base,
            instructions: "Implement.".to_owned(),
            acceptance: Vec::new(),
            authorization: Default::default(),
        })
        .expect("next task after release");
}

#[test]
fn cancellation_keeps_the_lease_until_the_owner_completes_teardown() {
    let fixture = Fixture::new();
    let (repository, base) = fixture.repository();
    let mut store = Store::open(&fixture.state).expect("store");
    store
        .register_repository(&RepositoryRegistration {
            id: "repo-main".to_owned(),
            path: fixture.text(&repository),
            owner: None,
            name: None,
            base_branch: None,
        })
        .expect("repository");
    store
        .admit_task(&TaskContract {
            id: "task-cancel".to_owned(),
            repository_id: "repo-main".to_owned(),
            base_sha: base.clone(),
            instructions: "Implement.".to_owned(),
            acceptance: Vec::new(),
            authorization: Default::default(),
        })
        .expect("task");
    let first = store
        .create_activation("task-cancel", "repo-main", "owner", |id| {
            Ok::<_, Error>((
                format!("terminal-cancel-{id}"),
                format!("/tmp/cancel-{id}/worktree"),
                format!("/tmp/cancel-{id}/brief.md"),
            ))
        })
        .expect("activation");

    let requested = store
        .cancel_activation("task-cancel")
        .expect("cancel request")
        .expect("active activation");
    assert_eq!(requested.state, "cancelling");
    let overlapping = store.create_activation("task-cancel", "repo-main", "owner", |id| {
        Ok::<_, Error>((
            format!("terminal-overlap-{id}"),
            format!("/tmp/overlap-{id}/worktree"),
            format!("/tmp/overlap-{id}/brief.md"),
        ))
    });
    assert!(matches!(overlapping, Err(Error::Conflict(_))));
    let blocked = store.admit_task(&TaskContract {
        id: "task-after-cancel".to_owned(),
        repository_id: "repo-main".to_owned(),
        base_sha: base.clone(),
        instructions: "Implement.".to_owned(),
        acceptance: Vec::new(),
        authorization: Default::default(),
    });
    assert!(matches!(blocked, Err(Error::Conflict(_))));

    assert!(store.complete_cancellation(first.id).expect("teardown"));
    let replacement = store
        .create_activation("task-cancel", "repo-main", "owner", |id| {
            Ok::<_, Error>((
                format!("terminal-replacement-{id}"),
                format!("/tmp/replacement-{id}/worktree"),
                format!("/tmp/replacement-{id}/brief.md"),
            ))
        })
        .expect("replacement activation");
    store
        .release_task_lease("task-cancel", replacement.id)
        .expect("release replacement");
}

#[test]
fn cancellation_does_not_overwrite_a_completed_activation() {
    let fixture = Fixture::new();
    let (repository, base) = fixture.repository();
    let mut store = Store::open(&fixture.state).expect("store");
    store
        .register_repository(&RepositoryRegistration {
            id: "repo-main".to_owned(),
            path: fixture.text(&repository),
            owner: None,
            name: None,
            base_branch: None,
        })
        .expect("repository");
    store
        .admit_task(&TaskContract {
            id: "task-accepted".to_owned(),
            repository_id: "repo-main".to_owned(),
            base_sha: base.clone(),
            instructions: "Implement.".to_owned(),
            acceptance: Vec::new(),
            authorization: Default::default(),
        })
        .expect("task");
    let activation = store
        .create_activation("task-accepted", "repo-main", "owner", |id| {
            Ok::<_, Error>((
                format!("terminal-accepted-{id}"),
                format!("/tmp/accepted-{id}/worktree"),
                format!("/tmp/accepted-{id}/brief.md"),
            ))
        })
        .expect("activation");
    assert!(
        store
            .freeze_candidate(activation.id, &base)
            .expect("freeze")
    );
    store
        .finish_activation(activation.id, "accepted", None)
        .expect("accepted");

    assert!(
        store
            .cancel_activation("task-accepted")
            .expect("cancel")
            .is_none()
    );
    assert_eq!(
        store
            .latest_activation("task-accepted")
            .expect("latest")
            .expect("activation")
            .state,
        "accepted"
    );
}

#[test]
fn host_checks_use_the_host_rustup_home_from_an_isolated_home() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    let host_home = fixture.path("host-home");
    fs::create_dir_all(host_home.join(".rustup")).expect("rustup home");
    let registration = fixture.json(
        "repository-rustup.json",
        &json!({"id": "repo-main", "path": fixture.text(&repository)}),
    );
    success(fixture.usine_with_home(&["repository", "register", &registration], &host_home));
    let checks = fixture.json(
        "checks-rustup.json",
        &json!({
            "projectCheck": {"command": "printf '%s' \"$RUSTUP_HOME\"", "timeoutSeconds": 30},
            "acceptanceChecks": [],
        }),
    );
    success(fixture.usine_with_home(
        &["repository", "configure-checks", "repo-main", &checks],
        &host_home,
    ));
    success(fixture.usine_with_home(
        &[
            "task",
            "submit",
            &fixture.task("task-rustup", &base, json!([])),
        ],
        &host_home,
    ));

    let activation =
        success(fixture.usine_with_home(&["task", "activate", "task-rustup"], &host_home));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    assert_eq!(
        activation["checks"][0]["stdout"].as_str(),
        host_home.join(".rustup").to_str()
    );
    let launch = fs::read_to_string(fixture.path("hc-launch.json")).expect("hc launch");
    assert!(
        launch.contains(&format!(
            "RUSTUP_HOME={}",
            host_home.join(".rustup").display()
        )),
        "{launch}"
    );
}

#[test]
fn resolves_a_relative_state_directory_before_using_git_and_hc() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    let registration = fixture.json(
        "repository-relative.json",
        &json!({"id": "repo-main", "path": fixture.text(&repository)}),
    );
    let checks = fixture.json(
        "checks-relative.json",
        &json!({
            "projectCheck": {"command": "printf project", "timeoutSeconds": 30},
            "acceptanceChecks": [],
        }),
    );
    success(fixture.usine_relative(&["repository", "register", &registration], "relative-state"));
    success(fixture.usine_relative(
        &["repository", "configure-checks", "repo-main", &checks],
        "relative-state",
    ));
    success(fixture.usine_relative(
        &[
            "task",
            "submit",
            &fixture.task("task-relative", &base, json!([])),
        ],
        "relative-state",
    ));

    let activation =
        success(fixture.usine_relative(&["task", "activate", "task-relative"], "relative-state"));
    assert_eq!(activation["state"].as_str(), Some("accepted"));
    assert!(
        fixture
            .root
            .join("relative-state")
            .join(DATABASE_FILE_NAME)
            .exists()
    );
    let launch: Value = serde_json::from_str(
        &fs::read_to_string(fixture.path("hc-launch.json")).expect("hc launch"),
    )
    .expect("launch JSON");
    let cwd = launch["cwd"].as_str().expect("launch cwd");
    assert!(Path::new(cwd).is_absolute(), "{cwd}");
}

#[test]
fn hc_get_failures_never_remove_a_terminal() {
    for mode in [
        "FAKE_HC_GET_INVALID",
        "FAKE_HC_GET_FOREIGN",
        "FAKE_HC_GET_TRANSPORT",
    ] {
        let fixture = Fixture::new();
        fixture.codex("cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n");
        let (repository, base) = fixture.repository();
        fixture.register(&repository);
        fixture.configure("printf project", &[]);
        fixture.usine(&[
            "task",
            "submit",
            &fixture.task("task-hc-get", &base, json!([])),
        ]);

        let error =
            failure(fixture.usine_with_env(&["task", "activate", "task-hc-get"], &[(mode, "1")]));
        assert!(error.contains("retained for recovery"), "{mode}: {error}");
        let activation = task_activation(&fixture, "task-hc-get");
        assert_eq!(activation["state"].as_str(), Some("running"), "{mode}");
        assert_eq!(fixture.hc_records().len(), 1, "{mode}");
        assert_eq!(fixture.worktrees(&repository).len(), 2, "{mode}");
        let blocked = failure(fixture.usine(&[
            "task",
            "submit",
            &fixture.task("task-after-hc-get", &base, json!([])),
        ]));
        assert!(
            blocked.contains("already has active writer task"),
            "{mode}: {blocked}"
        );

        let cancel_output = fixture.usine(&["task", "cancel", "task-hc-get"]);
        assert!(
            cancel_output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&cancel_output.stderr)
        );
        let cancelled: Value = serde_json::from_slice(&cancel_output.stdout).expect("cancel JSON");
        assert_eq!(cancelled["state"].as_str(), Some("cancelled"), "{mode}");
        assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new(), "{mode}");
        assert_eq!(
            fixture.worktrees(&repository),
            vec![fixture.canonical_text(&repository)],
            "{mode}"
        );
        success(fixture.usine(&[
            "task",
            "submit",
            &fixture.task("task-after-hc-get", &base, json!([])),
        ]));
    }
}

#[test]
fn cancellation_prevents_pinning_after_the_candidate_is_frozen() {
    let fixture = Fixture::new();
    let (repository, base) = fixture.repository();
    let mut store = Store::open(&fixture.state).expect("store");
    store
        .register_repository(&RepositoryRegistration {
            id: "repo-main".to_owned(),
            path: fixture.text(&repository),
            owner: None,
            name: None,
            base_branch: None,
        })
        .expect("repository");
    store
        .admit_task(&TaskContract {
            id: "task-pin".to_owned(),
            repository_id: "repo-main".to_owned(),
            base_sha: base.clone(),
            instructions: "Implement.".to_owned(),
            acceptance: Vec::new(),
            authorization: Default::default(),
        })
        .expect("task");
    let activation = store
        .create_activation("task-pin", "repo-main", "owner", |id| {
            Ok::<_, Error>((
                format!("terminal-pin-{id}"),
                format!("/tmp/pin-{id}/worktree"),
                format!("/tmp/pin-{id}/brief.md"),
            ))
        })
        .expect("activation");
    assert!(
        store
            .freeze_candidate(activation.id, &base)
            .expect("freeze")
    );
    let cancelled = store
        .cancel_activation("task-pin")
        .expect("cancel")
        .expect("active activation");
    let mut pinned = false;
    let result = store
        .with_checking_activation(activation.id, || {
            pinned = true;
            Ok::<_, Error>(())
        })
        .expect("pin fence");
    assert!(result.is_none());
    assert!(!pinned);
    assert!(store.complete_cancellation(cancelled.id).expect("teardown"));
}

#[test]
fn cancels_a_running_activation_before_releasing_the_next_writer() {
    let fixture = Fixture::new();
    fixture.codex("sleep 30\n");
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-cancelled", &base, json!([])),
    ]);

    let child = fixture
        .command()
        .arg("--state-dir")
        .arg(&fixture.state)
        .args(["task", "activate", "task-cancelled"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn activation");
    for _ in 0..100 {
        if !fixture.hc_records().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!fixture.hc_records().is_empty(), "activation did not start");

    let cancelled = success(fixture.usine(&["task", "cancel", "task-cancelled"]));
    assert_eq!(cancelled["state"].as_str(), Some("cancelled"));

    let output = child.wait_with_output().expect("activation result");
    assert!(
        output.status.success(),
        "activation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let activation: Value = serde_json::from_slice(&output.stdout).expect("activation JSON");
    assert_eq!(activation["state"].as_str(), Some("cancelled"));
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );

    let next = fixture.task("task-after-cancel", &base, json!([]));
    success(fixture.usine(&["task", "submit", &next]));
}

#[test]
fn cancel_settles_an_activation_whose_owner_died() {
    let fixture = Fixture::new();
    fixture.codex("sleep 30\n");
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-orphan", &base, json!([])),
    ]);

    let mut child = fixture
        .command()
        .arg("--state-dir")
        .arg(&fixture.state)
        .args(["task", "activate", "task-orphan"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn activation");
    for _ in 0..100 {
        if !fixture.hc_records().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!fixture.hc_records().is_empty(), "activation did not start");
    child.kill().expect("kill activation owner");
    child.wait().expect("reap activation owner");

    let cancelled = success(fixture.usine(&["task", "cancel", "task-orphan"]));
    assert_eq!(cancelled["state"].as_str(), Some("cancelled"));
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
    success(fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-after-orphan", &base, json!([])),
    ]));
}

#[test]
fn cancellation_kills_a_long_running_host_check_process_group() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    let pid_file = fixture.path("check.pid");
    fixture.configure(
        &format!("echo $$ > '{}'; sleep 30", pid_file.display()),
        &[],
    );
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-check-cancel", &base, json!([])),
    ]);

    let child = fixture
        .command()
        .arg("--state-dir")
        .arg(&fixture.state)
        .args(["task", "activate", "task-check-cancel"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn activation");
    for _ in 0..100 {
        if pid_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let pid = fs::read_to_string(&pid_file).expect("check pid");
    let pid = pid.trim();

    let cancelled = success(fixture.usine(&["task", "cancel", "task-check-cancel"]));
    assert_eq!(cancelled["state"].as_str(), Some("cancelled"));

    let output = child.wait_with_output().expect("activation result");
    assert!(
        output.status.success(),
        "activation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let activation: Value = serde_json::from_slice(&output.stdout).expect("activation JSON");
    assert_eq!(activation["state"].as_str(), Some("cancelled"));
    let alive = Command::new("/bin/kill")
        .arg("-0")
        .arg(pid)
        .output()
        .expect("probe check process");
    assert!(!alive.status.success(), "check process {pid} survived");
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
    success(fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-after-check-cancel", &base, json!([])),
    ]));
}

#[test]
fn pins_candidates_for_task_ids_that_are_not_git_ref_components() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);

    for task_id in ["task.lock", "task..1"] {
        fixture.usine(&["task", "submit", &fixture.task(task_id, &base, json!([]))]);
        let activation = success(fixture.activate(task_id, None));
        assert_eq!(activation["state"].as_str(), Some("accepted"), "{task_id}");
        let candidate = activation["candidateSha"].as_str().expect("candidate");
        assert_eq!(
            fixture.candidate(&repository, candidate),
            candidate,
            "{task_id}"
        );
    }
}

#[test]
fn settles_an_ambiguous_terminal_start_before_releasing_the_writer() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    fixture.configure("printf project", &[]);
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-ambiguous-start", &base, json!([])),
    ]);

    let activation = success(fixture.usine_with_env(
        &["task", "activate", "task-ambiguous-start"],
        &[("FAKE_HC_RUN_AMBIGUOUS", "1")],
    ));
    assert_eq!(activation["state"].as_str(), Some("failed"));
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(
        fixture.worktrees(&repository),
        vec![fixture.canonical_text(&repository)]
    );
    success(fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-after-ambiguous-start", &base, json!([])),
    ]));
}

#[test]
fn cancel_fails_closed_when_the_owner_dies_during_a_check() {
    let fixture = Fixture::new();
    fixture.codex(
        "cd \"$cd_path\"\nprintf ok > worker.txt\ngit add worker.txt\ngit commit -q -m worker\n",
    );
    let (repository, base) = fixture.repository();
    fixture.register(&repository);
    let pid_file = fixture.path("check-orphan.pid");
    fixture.configure(
        &format!("echo $$ > '{}'; sleep 30", pid_file.display()),
        &[],
    );
    fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-check-orphan", &base, json!([])),
    ]);

    let mut child = fixture
        .command()
        .arg("--state-dir")
        .arg(&fixture.state)
        .args(["task", "activate", "task-check-orphan"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn activation");
    for _ in 0..100 {
        if pid_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let pid = fs::read_to_string(&pid_file).expect("check pid");
    let pid = pid.trim();
    child.kill().expect("kill activation owner");
    child.wait().expect("reap activation owner");

    let error = failure(fixture.usine(&["task", "cancel", "task-check-orphan"]));
    assert!(error.contains("entered host checks"), "{error}");
    let activation = task_activation(&fixture, "task-check-orphan");
    assert_eq!(activation["state"].as_str(), Some("cancelling"));
    assert_eq!(fixture.hc_records(), Vec::<PathBuf>::new());
    assert_eq!(fixture.worktrees(&repository).len(), 2);
    let blocked = failure(fixture.usine(&[
        "task",
        "submit",
        &fixture.task("task-after-check-orphan", &base, json!([])),
    ]));
    assert!(
        blocked.contains("already has active writer task"),
        "{blocked}"
    );

    // Test cleanup uses the PID marker it created, not a process group recovered
    // from SQLite.
    let _ = Command::new("/bin/kill")
        .arg("-KILL")
        .arg("--")
        .arg(format!("-{pid}"))
        .output();
}
