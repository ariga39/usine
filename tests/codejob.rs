use std::env;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tempfile::TempDir;
use usine::store::{self, CodeJobStatus, DeliveryJobKind, PullRequestFact, TaskDecision};

const USINE: &str = env!("CARGO_BIN_EXE_usine");
const MANUAL_DAEMON: &[&str] = &["--mode", "manual"];

const MSB_SCRIPT: &str = r#"#!/bin/sh
set -u
dir="${FAKE_MSB_DIR:?}"
log="${FAKE_MSB_LOG:?}"
mkdir -p "$dir"
printf 'invoke %s\n' "${1:-}" >> "$log"
case "${1:-}" in
  --version)
    printf 'msb fake\n'
    exit 0
    ;;
  list)
    scenario="commit"
    if [ -f "$dir/scenario" ]; then
      scenario="$(cat "$dir/scenario")"
    fi
    if [ "$scenario" = "runtime_unavailable" ]; then
      echo "runtime state is unreachable" >&2
      exit 1
    fi
    exit 0
    ;;
  rm|remove)
    shift
    name=""
    for argument in "$@"; do
      case "$argument" in
        -*) ;;
        *) name="$argument" ;;
      esac
    done
    printf 'rm %s\n' "$name" >> "$log"
    scenario="commit"
    if [ -f "$dir/scenario" ]; then
      scenario="$(cat "$dir/scenario")"
    fi
    case "$scenario" in
      verifier_remove_fails)
        case "$name" in
          *-verifier)
            echo "verifier removal failed" >&2
            exit 1
            ;;
        esac
        ;;
      implementer_remove_fails|hold_cleanup_fails)
        case "$name" in
          *-implementer)
            echo "implementer removal failed" >&2
            exit 1
            ;;
        esac
        ;;
      implementer_absent)
        case "$name" in
          *-implementer)
            echo "error: sandbox not found: $name" >&2
            exit 1
            ;;
        esac
        ;;
      implementer_absent_verifier_remove_fails)
        case "$name" in
          *-implementer)
            echo "error: sandbox not found: $name" >&2
            exit 1
            ;;
          *-verifier)
            echo "verifier removal failed" >&2
            exit 1
            ;;
        esac
        ;;
    esac
    if [ -f "$dir/cleanup-stall" ]; then
      : > "$dir/cleanup-stall-started"
      attempts=0
      while [ ! -f "$dir/cleanup-release" ]; do
        attempts=$((attempts + 1))
        [ "$attempts" -ge 600 ] && exit 8
        sleep 0.05
      done
    fi
    exit 0
    ;;
  run)
    shift
    name=""
    mounts=""
    envs=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --name)
          name="$2"
          shift 2
          ;;
        --max-duration)
          shift 2
          ;;
        --no-tty|--quiet)
          shift
          ;;
        --mount-dir)
          mounts="$mounts$2
"
          shift 2
          ;;
        --env)
          envs="$envs$2
"
          shift 2
          ;;
        --)
          shift
          break
          ;;
        *)
          shift
          ;;
      esac
    done
    printf 'run %s\n' "$name" >> "$log"
    parse_mount() {
      spec="$1"
      host="${spec%%:*}"
      rest="${spec#*:}"
      guest="${rest%%:*}"
      options=""
      case "$rest" in
        *:*) options="${rest#*:}" ;;
      esac
    }
    for mount in $mounts; do
      parse_mount "$mount"
      if [ "$guest" = "/usine/brief" ]; then
        if [ "$options" != "ro" ]; then
          echo "brief mount must be read-only: $mount" >&2
          exit 40
        fi
        printf 'mount /usine/brief ro\n' >> "$log"
      elif [ "$guest" = "/usine/exchange" ]; then
        if [ -n "$options" ]; then
          echo "exchange mount must remain writable: $mount" >&2
          exit 41
        fi
        printf 'mount /usine/exchange writable\n' >> "$log"
      fi
    done
    old_ifs="$IFS"
    IFS='
'
    for pair in $envs; do
      key="${pair%%=*}"
      value="${pair#*=}"
      for mount in $mounts; do
        parse_mount "$mount"
        case "$value" in
          "$guest"|"$guest"/*) value="$host${value#"$guest"}" ;;
        esac
      done
      if [ "$key" = "USINE_WORK" ]; then
        value="$dir/work-$name"
        mkdir -p "$value"
      fi
      export "$key=$value"
    done
    bash_path="$1"
    script_path="$2"
    for mount in $mounts; do
      parse_mount "$mount"
      case "$script_path" in
        "$guest"|"$guest"/*) script_path="$host${script_path#"$guest"}" ;;
      esac
    done
    IFS="$old_ifs"
    export FAKE_MSB_PID=$$
    scenario="commit"
    if [ -f "$dir/scenario" ]; then
      scenario="$(cat "$dir/scenario")"
    fi
    if [ "$scenario" = "hold_verify" ]; then
      case "$name" in
        *-verifier)
          : > "$dir/verify-hold-started"
          attempts=0
          while [ ! -f "$dir/release" ]; do
            attempts=$((attempts + 1))
            [ "$attempts" -ge 600 ] && exit 8
            sleep 0.05
          done
          ;;
      esac
    fi
    if [ "$scenario" = "verbose_msb_timeout" ]; then
      case "$name" in
        *-implementer)
          i=0
          while [ "$i" -lt 8 ]; do
            printf 'msb stdout %s\n' "$i"
            printf 'msb stderr %s\n' "$i" >&2
            i=$((i + 1))
          done
          while :; do sleep 0.05; done
          ;;
      esac
    fi
    "$bash_path" "$script_path"
    status=$?
    scenario="commit"
    if [ -f "$dir/scenario" ]; then
      scenario="$(cat "$dir/scenario")"
    fi
    case "$scenario" in
      verbose_msb_pass)
        i=0
        while [ "$i" -lt 4096 ]; do
          printf 'msb stdout %s\n' "$i"
          printf 'msb stderr %s\n' "$i" >&2
          i=$((i + 1))
        done
        ;;
      verbose_msb_fail_stdout)
        case "$name" in
          *-verifier)
            i=0
            while [ "$i" -lt 4096 ]; do
              printf 'msb stdout %s\n' "$i"
              i=$((i + 1))
            done
            status=7
            ;;
        esac
        ;;
      verbose_msb_fail_stderr)
        case "$name" in
          *-verifier)
            i=0
            while [ "$i" -lt 4096 ]; do
              printf 'msb stderr %s\n' "$i" >&2
              i=$((i + 1))
            done
            status=7
            ;;
        esac
        ;;
      verbose_msb_check_failure)
        case "$name" in
          *-verifier)
            printf 'verifier stdout marker\n'
            printf 'verifier stderr marker\n' >&2
            ;;
        esac
        ;;
    esac
    if [ "$status" -eq 0 ]; then
      case "$scenario" in
        candidate_symlink)
          case "$name" in
            *-implementer)
              rm -f "$USINE_EXCHANGE/candidate.bundle"
              ln -s base.bundle "$USINE_EXCHANGE/candidate.bundle"
              ;;
          esac
          ;;
        candidate_fifo)
          case "$name" in
            *-implementer)
              rm -f "$USINE_EXCHANGE/candidate.bundle"
              mkfifo "$USINE_EXCHANGE/candidate.bundle"
              ;;
          esac
          ;;
        candidate_garbage)
          case "$name" in
            *-implementer)
              printf 'not a git bundle\n' > "$USINE_EXCHANGE/candidate.bundle"
              ;;
          esac
          ;;
        candidate_multi_ref)
          case "$name" in
            *-implementer)
              cd "$USINE_WORK/repo" || exit 44
              git branch multi-a HEAD || exit 45
              git branch multi-b HEAD || exit 46
              rm -f "$USINE_EXCHANGE/candidate.bundle"
              git bundle create "$USINE_EXCHANGE/candidate.bundle" refs/heads/multi-a refs/heads/multi-b || exit 47
              ;;
          esac
          ;;
        candidate_tag)
          case "$name" in
            *-implementer)
              cd "$USINE_WORK/repo" || exit 44
              git tag -a -m "candidate tag fixture" candidate-tag HEAD || exit 45
              rm -f "$USINE_EXCHANGE/candidate.bundle"
              git bundle create "$USINE_EXCHANGE/candidate.bundle" refs/tags/candidate-tag || exit 46
              ;;
          esac
          ;;
        results_symlink)
          case "$name" in
            *-verifier)
              rm -rf "$USINE_EXCHANGE/results"
              ln -s "$USINE_BRIEF" "$USINE_EXCHANGE/results"
              printf 'results symlink stdout marker\n'
              printf 'results symlink stderr marker\n' >&2
              ;;
          esac
          ;;
        large_evidence)
          case "$name" in
            *-verifier)
              if [ -f "$USINE_EXCHANGE/results/project.output" ]; then
                yes x | head -c 131072 > "$USINE_EXCHANGE/results/project.output"
              fi
              ;;
          esac
          ;;
      esac
    fi
    exit "$status"
    ;;
esac
exit 0
"#;

const OPENCODE_SCRIPT: &str = r#"#!/bin/sh
set -u
dir="${FAKE_MSB_DIR:?}"
if [ -w "$USINE_BRIEF/brief.md" ]; then
  echo "the brief must be read-only" >&2
  exit 9
fi
case "$PWD" in
  "$USINE_EXCHANGE"/*)
    echo "checkout must not live inside the exchange" >&2
    exit 42
    ;;
esac
case "$PWD" in
  "$USINE_WORK"/*)
    ;;
  *)
    echo "checkout must live on guest-local storage" >&2
    exit 43
    ;;
esac
scenario="commit"
if [ -f "$dir/scenario" ]; then
  scenario="$(cat "$dir/scenario")"
fi
commit_changes() {
  printf 'implemented %s\n' "$USINE_EXCHANGE" >> implementation.txt
  git add -A
  git -c user.name='Usine Test' -c user.email='usine@example.invalid' commit -qm 'implement brief'
}
case "$scenario" in
  commit)
    commit_changes
    ;;
  resolve_sync)
    git checkout --ours -- implementation.txt || exit 9
    commit_changes
    ;;
  empty)
    ;;
  dirty)
    printf 'dirty\n' >> implementation.txt
    ;;
  fail)
    echo "implementer failed" >&2
    exit 7
    ;;
  non_descendant)
    git checkout -q --orphan unrelated || exit 10
    git rm -rqf . || true
    printf 'unrelated\n' > unrelated.txt
    git add unrelated.txt
    git -c user.name='Usine Test' -c user.email='usine@example.invalid' commit -qm 'unrelated'
    ;;
  hold|hold_cleanup_fails)
    : > "$dir/hold-started"
    attempts=0
    while [ ! -f "$dir/release" ]; do
      attempts=$((attempts + 1))
      [ "$attempts" -ge 600 ] && exit 8
      if [ -n "${FAKE_MSB_PID:-}" ] && ! kill -0 "$FAKE_MSB_PID" 2>/dev/null; then
        exit 143
      fi
      sleep 0.05
    done
    commit_changes
    ;;
  overlap)
    marker="$dir/active-$$"
    for active in "$dir"/active-*; do
      if [ -e "$active" ] && [ "$active" != "$marker" ]; then
        echo "overlapping implementer runs" >&2
        exit 40
      fi
    done
    : > "$marker"
    attempts=0
    while [ "$attempts" -lt 10 ]; do
      attempts=$((attempts + 1))
      sleep 0.05
    done
    rm -f "$marker"
    commit_changes
    ;;
  concurrent)
    : > "$dir/concurrent-$$"
    count=0
    attempts=0
    while [ "$count" -lt 2 ]; do
      attempts=$((attempts + 1))
      [ "$attempts" -ge 200 ] && exit 8
      count="$(ls "$dir"/concurrent-* 2>/dev/null | wc -l | tr -d ' ')"
      [ "$count" -ge 2 ] && break
      sleep 0.05
    done
    [ "$count" -ge 2 ] || exit 8
    commit_changes
    ;;
  *)
    commit_changes
    ;;
esac
exit 0
"#;

const GIT_SCRIPT: &str = r#"#!/bin/sh
set -u
dir="${FAKE_MSB_DIR:?}"
scenario="commit"
if [ -f "$dir/scenario" ]; then
  scenario="$(cat "$dir/scenario")"
fi
delay=0
daemon_git=0
case " $* " in
  *" -C "*) daemon_git=1 ;;
esac
if [ "$daemon_git" -eq 1 ]; then
  case "$scenario" in
    delayed_candidate_verify)
      case " $* " in
        *" bundle verify "*) delay=1 ;;
      esac
      ;;
  esac
  case " $* " in
    *" bundle create "*)
      case "$scenario" in
        delayed_bundle_export)
          delay=1
          ;;
        delayed_verify_bundle)
          count=0
          if [ -f "$dir/git-bundle-count" ]; then
            count="$(cat "$dir/git-bundle-count")"
          fi
          count=$((count + 1))
          printf '%s' "$count" > "$dir/git-bundle-count"
          [ "$count" -ge 2 ] && delay=1
          ;;
      esac
      ;;
  esac
fi
if [ "$delay" -eq 1 ]; then
  printf '%s\n' "$$" > "$dir/git-bundle-delay.pid"
  : > "$dir/git-bundle-delay-started"
  while [ ! -f "$dir/git-bundle-release" ]; do
    sleep 0.05
  done
fi
case "$scenario" in
  delayed_delivery_push)
    case " $* " in
      *" push "*)
        : > "$dir/delivery-push-started"
        while [ ! -f "$dir/delivery-push-release" ]; do
          sleep 0.05
        done
        ;;
    esac
    ;;
  stalled_campaign_fetch)
    case " $* " in
      *" fetch "*)
        case " $* " in
          *"acme/widgets.git"*)
            : > "$dir/campaign-fetch-started"
            while [ ! -f "$dir/campaign-fetch-release" ]; do
              sleep 0.05
            done
            ;;
        esac
        ;;
    esac
    ;;
esac
exec "${FAKE_REAL_GIT:?}" "$@"
"#;

struct Fake {
    bin: PathBuf,
    data: PathBuf,
    log: PathBuf,
    real_git: PathBuf,
}

impl Fake {
    fn new(root: &Path) -> Self {
        let bin = root.join("bin");
        let data = root.join("fake");
        fs::create_dir_all(&bin).expect("fake bin");
        fs::create_dir_all(&data).expect("fake data");
        write_executable(&bin.join("msb"), MSB_SCRIPT);
        write_executable(&bin.join("opencode"), OPENCODE_SCRIPT);
        write_executable(&bin.join("git"), GIT_SCRIPT);
        let real_git = find_real_git(&bin);
        Self {
            bin,
            data,
            log: root.join("msb.log"),
            real_git,
        }
    }

    fn apply(&self, command: &mut Command) {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            env::var("PATH").unwrap_or_default()
        );
        command
            .env("USINE_MSB", self.bin.join("msb"))
            .env("FAKE_MSB_DIR", &self.data)
            .env("FAKE_MSB_LOG", &self.log)
            .env("FAKE_REAL_GIT", &self.real_git)
            .env("USINE_GITHUB_TOKEN", "test-token")
            .env("PATH", path);
    }

    fn scenario(&self, scenario: &str) {
        fs::write(self.data.join("scenario"), scenario).expect("scenario");
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn calls(&self) -> Vec<String> {
        self.log_text()
            .lines()
            .filter(|line| line.starts_with("run ") || line.starts_with("rm "))
            .map(str::to_owned)
            .collect()
    }
}

fn find_real_git(fake_bin: &Path) -> PathBuf {
    if let Some(path) = env::var_os("PATH") {
        for directory in env::split_paths(&path) {
            let candidate = directory.join("git");
            if candidate != fake_bin.join("git") && candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("git")
}

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("fake executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("fake executable mode");
}

struct Daemon {
    child: Child,
    state: PathBuf,
    log: PathBuf,
}

impl Daemon {
    fn start(state: &Path, fake: &Fake) -> Self {
        Self::start_with(state, fake, &[], &[])
    }

    fn start_with(state: &Path, fake: &Fake, args: &[&str], environment: &[(&str, &str)]) -> Self {
        fs::create_dir_all(state).expect("state directory");
        let log = state.with_extension("daemon.log");
        let log_file = File::create(&log).expect("daemon log");
        let mut command = Command::new(USINE);
        command
            .arg("--state-dir")
            .arg(state)
            .arg("daemon")
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        fake.apply(&mut command);
        command.envs(environment.iter().copied());
        let child = command.spawn().expect("start daemon");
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
                panic!("daemon did not become ready:\n{}", self.log_text());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn shutdown(mut self) -> ExitStatus {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).expect("daemon pid"));
        kill(pid, Signal::SIGTERM).expect("signal daemon");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().expect("inspect daemon") {
                return status;
            }
            if Instant::now() >= deadline {
                panic!("daemon did not stop:\n{}", self.log_text());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn state_path(temporary: &TempDir, name: &str) -> PathBuf {
    let state = temporary.path().join(name);
    fs::create_dir_all(&state).expect("state directory");
    state
}

fn usine(state: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(USINE);
    command.arg("--state-dir").arg(state).args(arguments);
    command
}

fn run_json(state: &Path, arguments: &[&str]) -> Value {
    success(usine(state, arguments).output().expect("run usine"))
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

fn failure(state: &Path, arguments: &[&str]) -> String {
    failure_output(usine(state, arguments).output().expect("run usine"))
}

fn failure_output(output: Output) -> String {
    assert!(
        !output.status.success(),
        "usine unexpectedly succeeded\nstdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn register(state: &Path, path: &Path) -> Value {
    run_json(
        state,
        &[
            "repository",
            "register",
            path.to_str().expect("repository path"),
        ],
    )
}

fn configure(
    state: &Path,
    repository: i64,
    project_check: &str,
    max_duration_seconds: u64,
) -> Value {
    let repository = repository.to_string();
    let max_duration = max_duration_seconds.to_string();
    let mut command = usine(
        state,
        &[
            "repository",
            "configure",
            &repository,
            "--image",
            "usine-test:latest",
            "--project-check",
            project_check,
            "--max-duration-seconds",
            &max_duration,
            "--author-name",
            "Usine Test",
            "--author-email",
            "usine@example.invalid",
        ],
    );
    success(command.output().expect("configure repository"))
}

fn configure_delivery(
    state: &Path,
    repository: i64,
    owner: &str,
    name: &str,
    base_branch: &str,
) -> Value {
    let repository = repository.to_string();
    run_json(
        state,
        &[
            "repository",
            "configure-delivery",
            &repository,
            "--owner",
            owner,
            "--name",
            name,
            "--base-branch",
            base_branch,
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "compte-rendu",
        ],
    )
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

fn campaign_get(state: &Path, campaign_id: i64) -> Value {
    run_json(state, &["campaign", "get", &campaign_id.to_string()])
}

fn wait_for_campaign_proposal(
    state: &Path,
    campaign_id: i64,
    key: &str,
    predicate: impl Fn(&Value) -> bool,
    timeout: Duration,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let campaign = campaign_get(state, campaign_id);
        let proposal = campaign["proposals"]
            .as_array()
            .and_then(|proposals| proposals.iter().find(|proposal| proposal["key"] == key))
            .unwrap_or_else(|| panic!("{key} must exist in campaign {campaign_id}"))
            .clone();
        if predicate(&proposal) {
            return proposal;
        }
        if Instant::now() >= deadline {
            panic!("campaign proposal {key} did not reach the expected state: {proposal}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn admit(state: &Path, repository: i64, base_sha: &str, acceptance: &[&str]) -> Value {
    admit_with_checks(state, repository, base_sha, acceptance, &[])
}

fn admit_with_checks(
    state: &Path,
    repository: i64,
    base_sha: &str,
    acceptance: &[&str],
    checks: &[String],
) -> Value {
    let repository = repository.to_string();
    let mut command = usine(
        state,
        &[
            "task",
            "admit",
            "--repository",
            &repository,
            "--base-sha",
            base_sha,
        ],
    );
    for item in acceptance {
        command.arg("--acceptance").arg(item);
    }
    for check in checks {
        command.arg("--acceptance-check").arg(check);
    }
    success(command.output().expect("admit task"))
}

fn task_get(state: &Path, task: &Value) -> Value {
    let id = task["id"].as_i64().expect("task id").to_string();
    run_json(state, &["task", "get", &id])
}

fn job_get(state: &Path, job: &Value) -> Value {
    let id = job["id"].as_i64().expect("job id").to_string();
    run_json(state, &["job", "get", &id])
}

fn job_get_for_task(state: &Path, task: &Value) -> Value {
    let id = task["id"].as_i64().expect("task id").to_string();
    run_json(state, &["job", "get", "--task", &id])
}

fn run_task(state: &Path, task: &Value) -> Value {
    let id = task["id"].as_i64().expect("task id").to_string();
    success(
        usine(state, &["task", "run", &id])
            .output()
            .expect("run task"),
    )
}

fn spawn_task_run(state: &Path, task: &Value) -> Child {
    let id = task["id"].as_i64().expect("task id").to_string();
    usine(state, &["task", "run", &id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn task run")
}

fn child_json(child: Child) -> Value {
    success(child.wait_with_output().expect("wait for task run"))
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

fn head_sha(path: &Path) -> String {
    git_stdout(path, &["rev-parse", "HEAD"])
}

fn git(path: &Path, arguments: &[&str]) {
    let output = git_output(path, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_stdout(path: &Path, arguments: &[&str]) -> String {
    let output = git_output(path, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_output(path: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(path)
        .args(arguments)
        .output()
        .expect("run git")
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("path metadata")
        .permissions()
        .mode()
        & 0o777
}

fn wait_for_job_terminal(state: &Path, job_id: i64, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let output = usine(state, &["job", "get", &job_id.to_string()])
            .output()
            .expect("probe code job");
        if output.status.success() {
            let value: Value = serde_json::from_slice(&output.stdout).expect("job JSON");
            if value["status"] != "running" {
                return value;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "job {job_id} did not finish: stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_task_status(state: &Path, task: &Value, status: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    let id = task["id"].as_i64().expect("task id").to_string();
    loop {
        let task = run_json(state, &["task", "get", &id]);
        if task["status"] == status {
            return task;
        }
        if Instant::now() >= deadline {
            panic!("task {id} did not become {status}: {task}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            panic!("{} was not created", path.display());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn assert_only_implementer_vm(job: &Value, calls: &[String]) {
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    assert_eq!(
        calls,
        &[format!("run {implementer}"), format!("rm {implementer}")],
        "only the implementer VM may be created and removed"
    );
}

struct AdoptionFixture {
    state: PathBuf,
    source_path: PathBuf,
    remote_path: PathBuf,
    branch: String,
    base: String,
    external: String,
    task_id: i64,
}

/// Build one delivered Task whose PR head was independently pushed to a local
/// bare remote. Auto mode also needs a delivered wakeup and decision.
fn prepare_adoption(
    temporary: &TempDir,
    project_check: &str,
    acceptance_check: &str,
    mode: usine::daemon::DaemonMode,
) -> AdoptionFixture {
    let state =
        fs::canonicalize(state_path(temporary, "state")).expect("canonical state directory");
    let source_path = temporary.path().join("repository");
    init_repository(&source_path);
    let base = head_sha(&source_path);

    let remote_path = temporary.path().join("remote.git");
    fs::create_dir_all(&remote_path).expect("remote directory");
    git(&remote_path, &["init", "-q", "--bare"]);
    let remote_text = remote_path.to_str().expect("UTF-8 remote path");
    git(
        &source_path,
        &["push", "-q", remote_text, "HEAD:refs/heads/main"],
    );
    git(
        &source_path,
        &[
            "config",
            &format!("url.{remote_text}.insteadOf"),
            "https://github.com/usine-test-584/adoption-fixture.git",
        ],
    );

    let mut connection = store::open(&state).expect("database");
    let common_dir = fs::canonicalize(source_path.join(".git"))
        .expect("canonical common dir")
        .to_str()
        .expect("UTF-8 common dir")
        .to_owned();
    let repository = store::register_repository(&mut connection, &common_dir).expect("repository");
    store::set_repository_configuration(
        &mut connection,
        repository.id,
        &store::RepositoryConfiguration {
            image: "usine-test:latest".to_owned(),
            max_duration_seconds: 60,
            project_check: store::ProjectCheck {
                command: project_check.to_owned(),
                timeout_ms: 30_000,
            },
        },
    )
    .expect("configuration");
    store::update_repository(
        &mut connection,
        repository.id,
        &store::RepositoryUpdate {
            author_name: Some(Some("Usine Test".to_owned())),
            author_email: Some(Some("usine@example.invalid".to_owned())),
            ..store::RepositoryUpdate::default()
        },
    )
    .expect("author");
    let settings = store::DeliverySettings {
        owner: "usine-test-584".to_owned(),
        name: "adoption-fixture".to_owned(),
        base_branch: "main".to_owned(),
        trusted_reviewers: vec!["compte-rendu".to_owned()],
        checks: vec!["compte-rendu".to_owned()],
        wake_command: None,
        merge_method: Default::default(),
    };
    store::set_delivery_settings(&mut connection, repository.id, &settings)
        .expect("delivery settings");
    let task = store::admit_task_with(
        &mut connection,
        &store::NewTask {
            repository_id: repository.id,
            base_sha: base.clone(),
            title: None,
            instructions: None,
            acceptance: vec!["the external head remains accepted".to_owned()],
            acceptance_checks: vec![store::AcceptanceCheck {
                id: "frozen".to_owned(),
                command: acceptance_check.to_owned(),
                timeout_ms: 30_000,
            }],
            authorization: store::TaskAuthorization { merge: false },
        },
    )
    .expect("task");
    let branch = store::task_branch(
        &usine::git::state_namespace(&state).expect("state namespace"),
        task.id,
    );

    // The external clone has its own object database. The registered source
    // repository cannot verify this head until adoption fetches it.
    let external_path = temporary.path().join("external");
    let cloned = Command::new("git")
        .args([
            "clone",
            "-q",
            remote_text,
            external_path.to_str().expect("UTF-8 external path"),
        ])
        .output()
        .expect("clone remote");
    assert!(
        cloned.status.success(),
        "git clone failed: {}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    git(
        &external_path,
        &["checkout", "-q", "-b", &branch, "origin/main"],
    );
    fs::write(external_path.join("external.txt"), "independently pushed\n").expect("external file");
    git(&external_path, &["add", "."]);
    git(
        &external_path,
        &[
            "-c",
            "user.name=External Human",
            "-c",
            "user.email=external@example.invalid",
            "commit",
            "-qm",
            "independent external commit",
        ],
    );
    let external = head_sha(&external_path);
    git(&external_path, &["push", "-q", "origin", &branch]);
    assert!(
        !git_output(&source_path, &["cat-file", "-e", &external])
            .status
            .success(),
        "the registered repository must not already contain the external commit"
    );

    if mode == usine::daemon::DaemonMode::Manual {
        let initial = store::start_code_job(&mut connection, repository.id, task.id, &base, "test")
            .expect("initial job");
        store::finish_code_job(
            &mut connection,
            initial.id,
            CodeJobStatus::Succeeded,
            Some(&base),
            &[],
            None,
            false,
        )
        .expect("initial verification");
    }
    let delivery = serde_json::to_string(&settings).expect("delivery JSON");
    connection
        .execute(
            "UPDATE tasks SET status = 'checked', candidate_sha = ?1, published_sha = ?1, \
                 branch = ?2, delivery_pending = 1, delivery = ?3, merge_authorized = 0 \
             WHERE id = ?4",
            rusqlite::params![base, branch, delivery, task.id],
        )
        .expect("checked delivery task");
    store::record_pull_request(
        &mut connection,
        task.id,
        &PullRequestFact {
            number: 12,
            url: "https://example.invalid/pull/12".to_owned(),
            state: "open".to_owned(),
            head_sha: external.clone(),
            head_ref: branch.clone(),
            base_branch: "main".to_owned(),
            base_sha: String::new(),
            mergeable_state: None,
            merged: false,
            merge_commit_sha: None,
        },
    )
    .expect("pull request");
    if mode == usine::daemon::DaemonMode::Auto {
        let wakeup =
            store::start_head_change_notify_job(&mut connection, repository.id, task.id, &external)
                .expect("notify")
                .expect("external head wakeup");
        store::finish_notify_job(&mut connection, wakeup.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup finished");
        store::record_head_adoption_decision(
            &mut connection,
            task.id,
            &external,
            TaskDecision::Adopt,
        )
        .expect("adoption decision");
    }

    AdoptionFixture {
        state,
        source_path,
        remote_path,
        branch,
        base,
        external,
        task_id: task.id,
    }
}

fn adoption_calls(fake: &Fake, job: &Value) -> Vec<String> {
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert!(
        !fake
            .calls()
            .iter()
            .any(|call| call.contains("-implementer")),
        "adoption must not run an implementer VM: {:?}",
        fake.calls()
    );
    vec![format!("run {verifier}"), format!("rm {verifier}")]
}

#[test]
fn adoption_fetches_the_external_head_and_runs_only_the_verifier() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let project_check = "test -f external.txt && grep -q 'independently pushed' external.txt";
    let acceptance_check = "grep -qx 'independently pushed' external.txt";
    let fixture = prepare_adoption(
        &temporary,
        project_check,
        acceptance_check,
        usine::daemon::DaemonMode::Auto,
    );

    let daemon = Daemon::start(&fixture.state, &fake);
    let job = wait_for_job_terminal(&fixture.state, 1, Duration::from_secs(20));
    assert_eq!(job["status"], "succeeded", "{job}");
    assert_eq!(job["source_sha"], fixture.external);
    assert_eq!(job["candidate_sha"], fixture.external);
    assert!(job["repair_review_id"].is_null());
    assert!(job["sync_base_sha"].is_null());
    let checks = job["checks"].as_array().expect("check evidence");
    assert_eq!(checks.len(), 2, "{job}");
    assert_eq!(checks[0]["id"], "project");
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[1]["id"], "frozen");
    assert_eq!(checks[1]["kind"], "acceptance");
    assert_eq!(checks[1]["status"], "passed");
    assert_eq!(
        checks[1]["command"], acceptance_check,
        "the exact admitted acceptance must be frozen into verification"
    );

    let calls = fake.calls();
    assert_eq!(
        calls,
        adoption_calls(&fake, &job),
        "adoption runs only its verifier VM"
    );
    let task = run_json(
        &fixture.state,
        &["task", "get", &fixture.task_id.to_string()],
    );
    assert_eq!(task["status"], "checked", "{task}");
    assert_eq!(task["candidate_sha"], fixture.external);
    assert_eq!(task["published_sha"], fixture.external);
    assert_eq!(task["pr_number"], 12);
    assert_eq!(task["branch"], fixture.branch);

    let namespace = usine::git::state_namespace(&fixture.state).expect("state namespace");
    let fetched_ref = format!("refs/usine/{namespace}/adopt/{}/head", fixture.task_id);
    assert_eq!(
        git_stdout(&fixture.source_path, &["rev-parse", &fetched_ref]),
        fixture.external,
        "adoption must fetch the exact externally pushed head"
    );
    assert_eq!(
        git_stdout(
            &fixture.remote_path,
            &["rev-parse", &format!("refs/heads/{}", fixture.branch)]
        ),
        fixture.external,
        "adoption verifies the existing head without pushing"
    );

    daemon.stop();
    let connection = store::open(&fixture.state).expect("database");
    let delivery_jobs: i64 = connection
        .query_row("SELECT COUNT(*) FROM delivery_jobs", [], |row| row.get(0))
        .expect("delivery jobs");
    assert_eq!(delivery_jobs, 0, "adoption must not publish or merge");
    let merged: i64 = connection
        .query_row(
            "SELECT merged FROM pull_requests WHERE task_id = ?1",
            [fixture.task_id],
            |row| row.get(0),
        )
        .expect("pull request");
    assert_eq!(merged, 0);
}

#[test]
fn a_failed_adoption_verification_never_promotes_the_external_head() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let acceptance_check = "test -f never-present.txt";
    let fixture = prepare_adoption(
        &temporary,
        "true",
        acceptance_check,
        usine::daemon::DaemonMode::Auto,
    );

    let daemon = Daemon::start(&fixture.state, &fake);
    let job = wait_for_job_terminal(&fixture.state, 1, Duration::from_secs(20));
    assert_eq!(job["status"], "failed", "{job}");
    assert_eq!(job["source_sha"], fixture.external);
    let checks = job["checks"].as_array().expect("check evidence");
    assert_eq!(checks.len(), 2, "{job}");
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[1]["id"], "frozen");
    assert_eq!(checks[1]["status"], "failed");
    assert_eq!(checks[1]["command"], acceptance_check);
    assert_eq!(
        fake.calls(),
        adoption_calls(&fake, &job),
        "the verifier must run even when acceptance fails"
    );

    let task = run_json(
        &fixture.state,
        &["task", "get", &fixture.task_id.to_string()],
    );
    assert_eq!(task["status"], "failed", "{task}");
    assert_eq!(
        task["candidate_sha"], fixture.base,
        "a failed verifier cannot promote the external SHA"
    );
    assert_eq!(
        task["published_sha"], fixture.base,
        "a failed verifier leaves the published head untouched"
    );
    assert_eq!(task["delivery_pending"], false);
    assert!(
        task["failure"].as_str().is_some_and(
            |failure| failure.contains(&fixture.external) && failure.contains("verification")
        ),
        "the failed external head and verifier outcome must remain durable: {task}"
    );
    assert_eq!(
        git_stdout(
            &fixture.remote_path,
            &["rev-parse", &format!("refs/heads/{}", fixture.branch)]
        ),
        fixture.external,
        "a failed verification must not rewrite the external branch"
    );

    daemon.stop();
    let connection = store::open(&fixture.state).expect("database");
    let delivery_jobs: i64 = connection
        .query_row("SELECT COUNT(*) FROM delivery_jobs", [], |row| row.get(0))
        .expect("delivery jobs");
    assert_eq!(delivery_jobs, 0, "a failed adoption cannot permit a merge");
    let merged: i64 = connection
        .query_row(
            "SELECT merged FROM pull_requests WHERE task_id = ?1",
            [fixture.task_id],
            |row| row.get(0),
        )
        .expect("pull request");
    assert_eq!(merged, 0);
}

#[test]
fn runs_a_dual_vm_codejob_and_persists_check_evidence() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    let multiline = "if [ -f implementation.txt ]; then\n  echo implemented\nelse\n  exit 1\nfi";
    let acceptance = format!("changed={multiline}");
    let project_check = "case \"$PWD\" in \"$USINE_WORK\"/*) ;; *) exit 1;; esac\ncase \"$PWD\" in \"$USINE_EXCHANGE\"/*) exit 1;; esac\ntest -f implementation.txt";
    configure(&state, repository_id, project_check, 60);
    let task = admit_with_checks(
        &state,
        repository_id,
        &base_sha,
        &["implement the brief"],
        std::slice::from_ref(&acceptance),
    );
    let result = run_task(&state, &task);
    let job = result["job"].clone();
    let task = result["task"].clone();

    assert_eq!(task["status"], "checked", "{job}");
    assert_eq!(job["status"], "succeeded", "{job}");
    let candidate = job["candidate_sha"].as_str().expect("candidate SHA");
    assert_eq!(candidate.len(), 40);
    assert_eq!(task["candidate_sha"], candidate);
    assert_ne!(candidate, base_sha);

    let checks = job["checks"].as_array().expect("check evidence");
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["id"], "project");
    assert_eq!(checks[0]["kind"], "project");
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[1]["id"], "changed");
    assert_eq!(checks[1]["kind"], "acceptance");
    assert_eq!(checks[1]["status"], "passed");
    assert_eq!(checks[1]["command"], multiline);

    let log = fake.log_text();
    assert!(log.contains("mount /usine/brief ro"), "{log}");
    assert!(log.contains("mount /usine/exchange writable"), "{log}");

    let calls = fake.calls();
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        calls,
        vec![
            format!("run {implementer}"),
            format!("rm {implementer}"),
            format!("run {verifier}"),
            format!("rm {verifier}"),
        ],
        "the implementer VM must be removed before verification starts"
    );

    let job_id = job["id"].as_i64().expect("job id").to_string();
    assert!(
        !state.join("runs").join(&job_id).exists(),
        "exchange workspaces must be removed"
    );

    assert_eq!(job_get_for_task(&state, &task), job);
    assert!(failure(&state, &["job", "get", "--task", "999"]).contains("task 999 has no CodeJob"));

    daemon.stop();
    let daemon = Daemon::start(&state, &fake);
    assert_eq!(job_get(&state, &job), job);
    assert_eq!(job_get_for_task(&state, &task), job);
    assert_eq!(task_get(&state, &task), task);
    daemon.stop();
}

#[test]
fn runs_same_repository_tasks_concurrently_across_linked_worktrees() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    let linked = temporary.path().join("linked");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);
    git(
        &repository_path,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().expect("linked path"),
            "HEAD",
        ],
    );

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let linked_repository = register(&state, &linked);
    assert_eq!(
        repository["id"], linked_repository["id"],
        "linked worktrees share one canonical repository"
    );
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    fake.scenario("hold");
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    let second = admit(&state, repository_id, &base_sha, &["second"]);

    let first_run = spawn_task_run(&state, &first);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    let second_run = spawn_task_run(&state, &second);
    let deadline = Instant::now() + Duration::from_secs(10);
    while fake
        .log_text()
        .lines()
        .filter(|line| line.starts_with("run ") && line.ends_with("-implementer"))
        .count()
        < 2
    {
        assert!(
            Instant::now() < deadline,
            "linked worktree runs did not share the repository:\n{}",
            fake.log_text()
        );
        thread::sleep(Duration::from_millis(25));
    }

    fs::write(fake.data.join("release"), b"").expect("release runs");
    let first_result = child_json(first_run);
    let second_result = child_json(second_run);
    assert_eq!(
        first_result["task"]["status"], "checked",
        "{}",
        first_result["job"]
    );
    assert_eq!(
        second_result["task"]["status"], "checked",
        "{}",
        second_result["job"]
    );
    assert_eq!(first_result["job"]["status"], "succeeded");
    assert_eq!(second_result["job"]["status"], "succeeded");
    let calls = fake.calls();
    assert_eq!(calls.len(), 8, "each linked worktree run needs both VMs");
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("run ") && call.ends_with("-implementer"))
            .count(),
        2
    );

    daemon.stop();
}

#[test]
fn runs_independent_repositories_concurrently() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("concurrent");
    let state = state_path(&temporary, "state");
    let first_path = temporary.path().join("first");
    let second_path = temporary.path().join("second");
    init_repository(&first_path);
    init_repository(&second_path);

    let daemon = Daemon::start(&state, &fake);
    let first_repository = register(&state, &first_path);
    let second_repository = register(&state, &second_path);
    let first_repository_id = first_repository["id"].as_i64().expect("repository id");
    let second_repository_id = second_repository["id"].as_i64().expect("repository id");
    configure(&state, first_repository_id, "true", 20);
    configure(&state, second_repository_id, "true", 20);
    let first = admit(
        &state,
        first_repository_id,
        &head_sha(&first_path),
        &["first"],
    );
    let second = admit(
        &state,
        second_repository_id,
        &head_sha(&second_path),
        &["second"],
    );

    let first_run = spawn_task_run(&state, &first);
    let second_run = spawn_task_run(&state, &second);
    let first_result = child_json(first_run);
    let second_result = child_json(second_run);
    assert_eq!(
        first_result["task"]["status"], "checked",
        "{}",
        first_result["job"]
    );
    assert_eq!(
        second_result["task"]["status"], "checked",
        "{}",
        second_result["job"]
    );
    assert_ne!(first_result["job"]["id"], second_result["job"]["id"]);

    daemon.stop();
}

fn assert_implementer_failure(scenario: &str, expected: &str) {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario(scenario);
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(&state, repository_id, &base_sha, &["implement"]);
    let result = run_task(&state, &task);
    let job = &result["job"];
    assert_eq!(result["task"]["status"], "failed");
    assert_eq!(job["status"], "failed");
    assert!(job["candidate_sha"].is_null());
    assert_eq!(result["task"]["candidate_sha"], Value::Null);
    let failure = job["failure"].as_str().expect("failure");
    assert!(failure.contains(expected), "{failure}");
    assert_eq!(job["checks"].as_array().expect("checks").len(), 0);
    assert_only_implementer_vm(job, &fake.calls());

    daemon.stop();
}

#[test]
fn rejects_an_empty_implementer_run() {
    assert_implementer_failure("empty", "empty implementer run");
}

#[test]
fn rejects_a_dirty_guest_worktree() {
    assert_implementer_failure("dirty", "dirty guest working tree");
}

#[test]
fn rejects_a_failing_worker() {
    assert_implementer_failure("fail", "implementer failed");
}

#[test]
fn rejects_a_non_descendant_candidate() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("non_descendant");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(&state, repository_id, &base_sha, &["implement"]);
    let result = run_task(&state, &task);
    let job = &result["job"];
    assert_eq!(result["task"]["status"], "failed");
    assert_eq!(job["status"], "failed");
    assert!(job["candidate_sha"].is_null());
    let failure = job["failure"].as_str().expect("failure");
    assert!(failure.contains("not a descendant"), "{failure}");
    assert_eq!(
        git_stdout(
            &repository_path,
            &["for-each-ref", "--format=%(refname)", "refs/usine/"]
        ),
        "",
        "a rejected candidate must not leave a pinned ref"
    );
    assert_only_implementer_vm(job, &fake.calls());
    daemon.stop();
}

#[test]
fn rejects_a_linked_candidate_bundle() {
    assert_implementer_failure("candidate_symlink", "must be a regular file");
}

#[test]
fn rejects_a_special_candidate_bundle() {
    assert_implementer_failure("candidate_fifo", "must be a regular file");
}

#[test]
fn rejects_an_invalid_candidate_bundle() {
    assert_implementer_failure("candidate_garbage", "failed verification");
}

#[test]
fn rejects_an_implementer_cleanup_failure() {
    assert_implementer_failure("implementer_remove_fails", "cannot remove microsandbox");
}

#[test]
fn rejects_a_candidate_tag_object() {
    assert_implementer_failure("candidate_tag", "is not a commit");
}

#[test]
fn rejects_a_multi_ref_candidate_bundle() {
    assert_implementer_failure("candidate_multi_ref", "exactly one commit");
}

fn assert_verifier_failure(scenario: &str, expected: &str) -> (Value, Vec<String>) {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario(scenario);
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );
    let result = run_task(&state, &task);
    let job = result["job"].clone();
    assert_eq!(result["task"]["status"], "failed", "{job}");
    assert_eq!(job["status"], "failed", "{job}");
    assert!(job["candidate_sha"].is_string(), "{job}");
    assert_eq!(result["task"]["candidate_sha"], job["candidate_sha"]);
    assert_eq!(job["checks"].as_array().expect("checks").len(), 0, "{job}");
    let failure = job["failure"].as_str().expect("failure");
    assert!(failure.contains(expected), "{failure}");
    let calls = fake.calls();
    daemon.stop();
    (job, calls)
}

#[test]
fn rejects_a_linked_results_directory() {
    let (job, calls) = assert_verifier_failure(
        "results_symlink",
        "verification results must be a regular directory",
    );
    let failure = job["failure"].as_str().expect("failure");
    assert!(
        failure.contains("results symlink stdout marker"),
        "{failure}"
    );
    assert!(
        failure.contains("results symlink stderr marker"),
        "{failure}"
    );
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        calls,
        vec![
            format!("run {implementer}"),
            format!("rm {implementer}"),
            format!("run {verifier}"),
            format!("rm {verifier}"),
        ]
    );
}

#[test]
fn verification_cleanup_failure_prevents_success() {
    let (job, calls) =
        assert_verifier_failure("verifier_remove_fails", "cannot remove microsandbox");
    assert!(
        job["failure"]
            .as_str()
            .expect("failure")
            .contains("verifier removal failed")
    );
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        calls,
        vec![
            format!("run {implementer}"),
            format!("rm {implementer}"),
            format!("run {verifier}"),
            format!("rm {verifier}"),
        ]
    );
}

#[test]
fn bounds_large_evidence_reads() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("large_evidence");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );
    let result = run_task(&state, &task);
    let job = &result["job"];
    assert_eq!(result["task"]["status"], "checked", "{job}");
    assert_eq!(job["status"], "succeeded", "{job}");
    let checks = job["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["status"], "passed");
    let output = checks[0]["output"].as_str().expect("output");
    assert!(
        output.len() <= 64 * 1024 + 8,
        "evidence output was not bounded: {} bytes",
        output.len()
    );
    assert!(output.ends_with('…'), "truncation marker is missing");
    daemon.stop();
}

fn verbose_check(exit_code: i32) -> String {
    format!(
        "i=0\nwhile [ \"$i\" -lt 4096 ]; do\n  printf 'check stdout %s\\n' \"$i\"\n  printf 'check stderr %s\\n' \"$i\" >&2\n  i=$((i + 1))\ndone\nexit {exit_code}\n"
    )
}

#[test]
fn bounds_verbose_check_output_and_preserves_exit_status() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("commit");
    let state = state_path(&temporary, "state");
    let daemon = Daemon::start(&state, &fake);

    for (name, exit_code, task_status, job_status, check_status) in [
        ("passing", 0, "checked", "succeeded", "passed"),
        ("failing", 7, "failed", "failed", "failed"),
    ] {
        let repository_path = temporary.path().join(name);
        init_repository(&repository_path);
        let repository = register(&state, &repository_path);
        let repository_id = repository["id"].as_i64().expect("repository id");
        configure(&state, repository_id, &verbose_check(exit_code), 60);
        let task = admit(
            &state,
            repository_id,
            &head_sha(&repository_path),
            &["implement"],
        );
        let result = run_task(&state, &task);
        let job = &result["job"];
        assert_eq!(result["task"]["status"], task_status, "{job}");
        assert_eq!(job["status"], job_status, "{job}");
        let checks = job["checks"].as_array().expect("checks");
        assert_eq!(checks.len(), 1, "{job}");
        assert_eq!(checks[0]["exit_code"], exit_code, "{job}");
        assert_eq!(checks[0]["status"], check_status, "{job}");
        let output = checks[0]["output"].as_str().expect("output");
        assert!(
            output.len() <= 64 * 1024,
            "verbose check output was not bounded: {} bytes",
            output.len()
        );
        assert!(!output.is_empty());
    }

    daemon.stop();
}

#[test]
fn bounds_verbose_vm_capture_and_preserves_exit_status() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);

    let run_scenario = |scenario: &str| {
        fake.scenario(scenario);
        let task = admit(
            &state,
            repository_id,
            &head_sha(&repository_path),
            &["implement"],
        );
        run_task(&state, &task)
    };

    let passing = run_scenario("verbose_msb_pass");
    assert_eq!(passing["task"]["status"], "checked", "{passing}");
    assert_eq!(passing["job"]["status"], "succeeded", "{passing}");

    let failing_stdout = run_scenario("verbose_msb_fail_stdout");
    assert_eq!(
        failing_stdout["task"]["status"], "failed",
        "{failing_stdout}"
    );
    assert_eq!(
        failing_stdout["job"]["status"], "failed",
        "{failing_stdout}"
    );
    let failure = failing_stdout["job"]["failure"].as_str().expect("failure");
    assert!(failure.contains("exit code 7"), "{failing_stdout}");
    assert!(failure.contains("msb stdout 0"), "{failing_stdout}");

    let failing_stderr = run_scenario("verbose_msb_fail_stderr");
    assert_eq!(
        failing_stderr["task"]["status"], "failed",
        "{failing_stderr}"
    );
    assert_eq!(
        failing_stderr["job"]["status"], "failed",
        "{failing_stderr}"
    );
    let failure = failing_stderr["job"]["failure"].as_str().expect("failure");
    assert!(
        failure.len() <= 8192 + 64,
        "diagnostic capture was not bounded: {} bytes",
        failure.len()
    );
    assert!(failure.contains("msb stderr 0"), "{failing_stderr}");

    configure(&state, repository_id, "true", 1);
    let timed_out = run_scenario("verbose_msb_timeout");
    assert_eq!(timed_out["task"]["status"], "failed", "{timed_out}");
    assert_eq!(timed_out["job"]["status"], "failed", "{timed_out}");
    let failure = timed_out["job"]["failure"].as_str().expect("failure");
    assert!(failure.contains("exceeded 1 seconds"), "{timed_out}");
    assert!(failure.contains("msb stdout 0"), "{timed_out}");
    assert!(failure.contains("msb stderr 0"), "{timed_out}");
    assert!(
        failure.len() <= 8192 + 64,
        "timed-out diagnostic capture was not bounded: {} bytes",
        failure.len()
    );

    daemon.stop();
}

#[test]
fn keeps_run_artifacts_private_in_an_existing_public_state_directory() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = temporary.path().join("state");
    fs::create_dir_all(&state).expect("state directory");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).expect("public state directory");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );
    let first_run = spawn_task_run(&state, &task);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));

    assert_eq!(mode(&state), 0o755);
    assert_eq!(mode(&state.join("runs")), 0o700);
    assert_eq!(mode(&state.join("runs").join("1")), 0o700);

    fs::write(fake.data.join("release"), b"").expect("release first run");
    let result = child_json(first_run);
    assert_eq!(result["task"]["status"], "checked");
    assert_eq!(mode(&state), 0o755);
    daemon.stop();
}

#[test]
fn runs_codejobs_across_state_directories_with_shared_repository_refs() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let first_state = state_path(&temporary, "state-first");
    let second_state = state_path(&temporary, "state-second");
    let repository_path = temporary.path().join("repository");
    let linked = temporary.path().join("linked");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);
    git(
        &repository_path,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().expect("linked path"),
            "HEAD",
        ],
    );

    let first_daemon = Daemon::start(&first_state, &fake);
    let first_repository = register(&first_state, &repository_path);
    let first_repository_id = first_repository["id"].as_i64().expect("repository id");
    configure(&first_state, first_repository_id, "true", 60);
    let first = admit(&first_state, first_repository_id, &base_sha, &["first"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));

    let second_daemon = Daemon::start(&second_state, &fake);
    let second_repository = register(&second_state, &linked);
    assert_eq!(
        first_repository["common_dir"],
        second_repository["common_dir"]
    );
    let second_repository_id = second_repository["id"].as_i64().expect("repository id");
    configure(&second_state, second_repository_id, "true", 60);
    let second = admit(&second_state, second_repository_id, &base_sha, &["second"]);

    let second_run = spawn_task_run(&second_state, &second);
    let deadline = Instant::now() + Duration::from_secs(10);
    while fake
        .log_text()
        .lines()
        .filter(|line| line.starts_with("run ") && line.ends_with("-implementer"))
        .count()
        < 2
    {
        assert!(
            Instant::now() < deadline,
            "state directories did not share the repository refs:\n{}",
            fake.log_text()
        );
        thread::sleep(Duration::from_millis(25));
    }

    fs::write(fake.data.join("release"), b"").expect("release held runs");
    wait_for_task_status(&first_state, &first, "checked", Duration::from_secs(10));
    let second_result = child_json(second_run);
    assert_eq!(second_result["task"]["status"], "checked");
    assert_eq!(second_result["job"]["status"], "succeeded");

    first_daemon.stop();
    second_daemon.stop();
}

#[test]
fn delivery_pending_tasks_do_not_freeze_repository_work_within_the_state_directory() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("delayed_delivery_push");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    configure_delivery(&state, repository_id, "acme", "widgets", "main");
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    let outcome = run_task(&state, &first);
    assert_eq!(outcome["task"]["status"], "checked");
    assert_eq!(outcome["task"]["delivery_pending"], true);
    wait_for_file(
        &fake.data.join("delivery-push-started"),
        Duration::from_secs(10),
    );

    let second = admit(&state, repository_id, &base_sha, &["second"]);
    let second_run = run_task(&state, &second);
    assert_eq!(
        second_run["task"]["status"], "checked",
        "a PR awaiting publication review must not freeze another CodeJob: {}",
        second_run["job"]
    );
    assert_eq!(second_run["task"]["delivery_pending"], true);
    assert_eq!(task_get(&state, &first)["status"], "checked");
    assert_eq!(task_get(&state, &second)["status"], "checked");

    fs::write(fake.data.join("delivery-push-release"), b"").expect("release delivery pushes");
    daemon.stop();
}

#[test]
fn waits_for_author_before_automatic_implementation_and_resumes_when_configured() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    let id = repository_id.to_string();
    run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--image",
            "usine-test:latest",
            "--project-check",
            "true",
        ],
    );
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );

    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        task_get(&state, &task)["status"],
        "admitted",
        "a Task without a configured commit author must stay queued"
    );
    assert!(
        fake.calls().is_empty(),
        "automatic implementation must not start without an author"
    );

    run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--author-name",
            "Usine Test",
            "--author-email",
            "usine@example.invalid",
        ],
    );
    let checked = wait_for_task_status(&state, &task, "checked", Duration::from_secs(10));
    assert_eq!(checked["status"], "checked");
    assert_eq!(job_get(&state, &json!({ "id": 1 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn on_demand_run_survives_client_disconnect() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );

    let mut client = spawn_task_run(&state, &task);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    client.kill().expect("disconnect client");
    client.wait().expect("wait for client");
    fs::write(fake.data.join("release"), b"").expect("release disconnected run");

    let job = wait_for_job_terminal(&state, 1, Duration::from_secs(10));
    assert_eq!(job["status"], "succeeded", "{job}");
    assert_eq!(task_get(&state, &task)["status"], "checked");
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        fake.calls(),
        vec![
            format!("run {implementer}"),
            format!("rm {implementer}"),
            format!("run {verifier}"),
            format!("rm {verifier}"),
        ]
    );

    daemon.stop();
}

#[test]
fn preserves_fetch_head_and_isolates_candidates_across_state_directories() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("commit");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);
    let fetch_head = repository_path.join(".git").join("FETCH_HEAD");
    fs::write(&fetch_head, "operator fetch head\n").expect("FETCH_HEAD");

    let first_state = state_path(&temporary, "state-first");
    let second_state = state_path(&temporary, "state-second");
    let first_daemon = Daemon::start(&first_state, &fake);
    let second_daemon = Daemon::start(&second_state, &fake);

    let mut candidates = Vec::new();
    for state in [&first_state, &second_state] {
        let repository = register(state, &repository_path);
        let repository_id = repository["id"].as_i64().expect("repository id");
        configure(state, repository_id, "true", 60);
        let task = admit(state, repository_id, &base_sha, &["implement"]);
        let result = run_task(state, &task);
        assert_eq!(result["task"]["status"], "checked", "{}", result["job"]);
        candidates.push(
            result["job"]["candidate_sha"]
                .as_str()
                .expect("candidate")
                .to_owned(),
        );
    }
    assert_ne!(candidates[0], candidates[1]);

    assert_eq!(
        fs::read_to_string(&fetch_head).expect("FETCH_HEAD remains"),
        "operator fetch head\n"
    );
    let references = git_stdout(
        &repository_path,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/usine/",
        ],
    );
    let references = references.lines().collect::<Vec<_>>();
    assert_eq!(references.len(), 2, "{references:?}");
    assert!(
        references
            .iter()
            .all(|reference| !reference.contains("/exports/")),
        "{references:?}"
    );
    for candidate in &candidates {
        assert!(
            references
                .iter()
                .any(|reference| reference.ends_with(candidate)),
            "{candidate}: {references:?}"
        );
    }

    first_daemon.stop();
    second_daemon.stop();
}

#[test]
fn requires_configuration_source_and_runtime_before_recording_a_job() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("commit");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    let unconfigured = admit(&state, repository_id, &base_sha, &["implement"]);
    let stderr = failure(
        &state,
        &[
            "task",
            "run",
            &unconfigured["id"].as_i64().expect("task id").to_string(),
        ],
    );
    assert!(
        stderr.contains("no sandbox/check configuration"),
        "{stderr}"
    );
    assert_eq!(task_get(&state, &unconfigured)["status"], "admitted");
    assert!(failure(&state, &["job", "get", "1"]).contains("does not exist"));
    let unconfigured_id = unconfigured["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &unconfigured_id])["status"],
        "cancelled"
    );

    configure(&state, repository_id, "true", 60);
    let missing_source = admit(
        &state,
        repository_id,
        "0123456789abcdef0123456789abcdef01234567",
        &["implement"],
    );
    let missing_source =
        wait_for_task_status(&state, &missing_source, "failed", Duration::from_secs(10));
    assert!(
        missing_source["failure"]
            .as_str()
            .expect("failure")
            .contains("is not a commit in repository"),
        "{missing_source}"
    );
    assert!(failure(&state, &["job", "get", "1"]).contains("does not exist"));

    git(
        &repository_path,
        &[
            "-c",
            "user.name=Usine Test",
            "-c",
            "user.email=usine@example.invalid",
            "tag",
            "-a",
            "-m",
            "annotated fixture tag",
            "annotated",
        ],
    );
    let tagged_sha = git_stdout(&repository_path, &["rev-parse", "annotated"]);
    assert_eq!(
        git_stdout(&repository_path, &["cat-file", "-t", &tagged_sha]),
        "tag"
    );
    let tagged_source = admit(&state, repository_id, &tagged_sha, &["implement"]);
    let tagged_source =
        wait_for_task_status(&state, &tagged_source, "failed", Duration::from_secs(10));
    assert!(
        tagged_source["failure"]
            .as_str()
            .expect("failure")
            .contains("is not a commit in repository"),
        "{tagged_source}"
    );
    assert!(failure(&state, &["job", "get", "1"]).contains("does not exist"));
    assert!(
        fake.calls().is_empty(),
        "tag rejection must happen before any VM is created"
    );

    fake.scenario("runtime_unavailable");
    let runtime_task = admit(&state, repository_id, &base_sha, &["implement"]);
    let runtime_task =
        wait_for_task_status(&state, &runtime_task, "failed", Duration::from_secs(10));
    let runtime_failure = runtime_task["failure"].as_str().expect("failure");
    assert!(
        runtime_failure.contains("microsandbox runtime"),
        "{runtime_task}"
    );
    assert!(runtime_failure.contains("not ready"), "{runtime_task}");
    assert!(
        fake.log_text().contains("invoke --version"),
        "the version probe itself must succeed"
    );
    assert!(
        !fake.log_text().contains("invoke run"),
        "no VM may be created"
    );
    assert!(failure(&state, &["job", "get", "1"]).contains("does not exist"));

    fake.scenario("commit");
    let regular_source = admit(&state, repository_id, &base_sha, &["implement"]);
    let regular_result = run_task(&state, &regular_source);
    assert_eq!(regular_result["task"]["status"], "checked");
    assert_eq!(regular_result["job"]["status"], "succeeded");
    assert_eq!(regular_result["job"]["id"], 1);
    assert_eq!(
        job_get(&state, &regular_result["job"]),
        regular_result["job"]
    );

    daemon.stop();
}

#[test]
fn keeps_partial_check_output_when_the_verifier_vm_times_out() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("commit");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(
        &state,
        repository_id,
        "printf 'partial check marker\\n'; sleep 30",
        5,
    );
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );

    let result = run_task(&state, &task);
    let job = result["job"].clone();
    assert_eq!(result["task"]["status"], "failed", "{job}");
    assert_eq!(job["status"], "failed", "{job}");
    let checks = job["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 1, "{job}");
    assert_eq!(checks[0]["id"], "project");
    assert_eq!(checks[0]["status"], "failed");
    assert!(checks[0]["exit_code"].is_null(), "{job}");
    let output = checks[0]["output"].as_str().expect("check output");
    assert!(output.contains("partial check marker"), "{job}");
    let failure = job["failure"].as_str().expect("failure");
    assert!(failure.contains("maximum duration"), "{failure}");
    assert!(failure.contains("partial check marker"), "{failure}");
    assert!(!failure.contains("exited with code"), "{failure}");

    daemon.stop();
    let daemon = Daemon::start(&state, &fake);
    let restored = job_get(&state, &job);
    assert_eq!(restored["status"], "failed");
    assert!(restored["checks"][0]["exit_code"].is_null(), "{restored}");
    assert!(
        restored["checks"][0]["output"]
            .as_str()
            .expect("check output")
            .contains("partial check marker"),
        "{restored}"
    );
    assert_eq!(
        restored["failure"]
            .as_str()
            .expect("failure")
            .matches("partial check marker")
            .count(),
        1,
        "{restored}"
    );
    assert_eq!(task_get(&state, &task)["status"], "failed");
    daemon.stop();
}

#[test]
fn records_check_failure_evidence_durably() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("verbose_msb_check_failure");
    let state = state_path(&temporary, "state");
    let daemon = Daemon::start(&state, &fake);

    let first_path = temporary.path().join("first");
    init_repository(&first_path);
    let first_repository = register(&state, &first_path);
    let first_repository_id = first_repository["id"].as_i64().expect("repository id");
    configure(&state, first_repository_id, "true", 60);
    let first_checks = vec![
        "present=test -f implementation.txt".to_owned(),
        "missing=test -f not-there".to_owned(),
    ];
    let first_task = admit_with_checks(
        &state,
        first_repository_id,
        &head_sha(&first_path),
        &["implement"],
        &first_checks,
    );
    let first_result = run_task(&state, &first_task);
    let first_job = first_result["job"].clone();
    assert_eq!(first_result["task"]["status"], "failed");
    assert_eq!(first_job["status"], "failed");
    assert!(first_job["candidate_sha"].is_string());
    let checks = first_job["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 3, "{first_job}");
    assert_eq!(checks[0]["id"], "project");
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[1]["id"], "present");
    assert_eq!(checks[1]["status"], "passed");
    assert_eq!(checks[2]["id"], "missing");
    assert_eq!(checks[2]["status"], "failed");
    assert_eq!(checks[2]["exit_code"], 1);
    let failure = first_job["failure"].as_str().expect("failure");
    assert!(
        failure.contains("acceptance check \"missing\" exited with code 1"),
        "{failure}"
    );
    assert!(!failure.contains("verification VM failed"), "{failure}");
    assert!(failure.contains("verifier stdout marker"), "{failure}");
    assert!(failure.contains("verifier stderr marker"), "{failure}");
    assert_eq!(
        failure.matches("verifier stdout marker").count(),
        1,
        "{failure}"
    );
    assert_eq!(
        failure.matches("verifier stderr marker").count(),
        1,
        "{failure}"
    );

    let second_path = temporary.path().join("second");
    init_repository(&second_path);
    let second_repository = register(&state, &second_path);
    let second_repository_id = second_repository["id"].as_i64().expect("repository id");
    configure(&state, second_repository_id, "false", 60);
    let second_checks = vec!["never=test -f implementation.txt".to_owned()];
    let second_task = admit_with_checks(
        &state,
        second_repository_id,
        &head_sha(&second_path),
        &["implement"],
        &second_checks,
    );
    let second_result = run_task(&state, &second_task);
    let second_job = second_result["job"].clone();
    assert_eq!(second_result["task"]["status"], "failed");
    assert_eq!(second_job["status"], "failed");
    assert!(second_job["candidate_sha"].is_string());
    let checks = second_job["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["id"], "project");
    assert_eq!(checks[0]["status"], "failed");
    let failure = second_job["failure"].as_str().expect("failure");
    assert!(
        failure.contains("project check \"project\" exited with code 1"),
        "{failure}"
    );
    assert!(!failure.contains("verification VM failed"), "{failure}");
    assert!(failure.contains("verifier stdout marker"), "{failure}");
    assert!(failure.contains("verifier stderr marker"), "{failure}");

    daemon.stop();
    let daemon = Daemon::start(&state, &fake);
    assert_eq!(job_get(&state, &first_job), first_job);
    assert_eq!(job_get(&state, &second_job), second_job);
    daemon.stop();
}
#[test]
fn propagates_bundle_export_failure_before_launching_a_vm() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("commit");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["implement"],
    );
    fs::create_dir_all(
        state
            .join("runs")
            .join("1")
            .join("implementer")
            .join("exchange")
            .join("base.bundle"),
    )
    .expect("conflicting bundle path");

    let result = run_task(&state, &task);
    let job = &result["job"];
    assert_eq!(result["task"]["status"], "failed");
    assert_eq!(job["status"], "failed");
    let failure = job["failure"].as_str().expect("failure");
    assert!(failure.contains("cannot export source bundle"), "{failure}");
    assert!(fake.calls().is_empty(), "no VM may be created");
    assert_eq!(
        git_stdout(
            &repository_path,
            &["for-each-ref", "--format=%(refname)", "refs/usine/"]
        ),
        "",
        "the temporary export ref must be removed after a bundle failure"
    );
    daemon.stop();
}

fn wait_for_git_subprocess_exit(fake: &Fake, timeout: Duration) {
    let pid_path = fake.data.join("git-bundle-delay.pid");
    let text = fs::read_to_string(&pid_path).expect("git subprocess pid");
    let pid = Pid::from_raw(text.trim().parse::<i32>().expect("git subprocess pid"));
    let deadline = Instant::now() + timeout;
    loop {
        if kill(pid, None).is_err() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("git subprocess {pid} was not stopped");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn assert_cleanup_blocks_task_run(state: &Path, task: &Value) {
    let id = task["id"].as_i64().expect("task id").to_string();
    for _ in 0..40 {
        let stderr = failure(state, &["task", "run", &id]);
        if stderr.contains("uncleaned CodeJob VM") {
            return;
        }
        if stderr.contains("already has an active CodeJob") {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        panic!("task run was not blocked by pending cleanup: {stderr}");
    }
    panic!("task run never observed the pending cleanup block");
}

fn wait_for_run_count(fake: &Fake, count: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let runs = fake
            .calls()
            .iter()
            .filter(|call| call.starts_with("run "))
            .count();
        if runs >= count {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "only {runs} of {count} VM runs started:\n{}",
                fake.log_text()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn automatically_runs_same_repository_tasks_across_linked_worktrees() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("concurrent");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    let linked = temporary.path().join("linked");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);
    git(
        &repository_path,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().expect("linked path"),
            "HEAD",
        ],
    );

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let linked_repository = register(&state, &linked);
    assert_eq!(repository["id"], linked_repository["id"]);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let tasks = (0..2)
        .map(|index| {
            admit(
                &state,
                repository_id,
                &base_sha,
                &[&format!("task {index}")],
            )
        })
        .collect::<Vec<_>>();

    for task in &tasks {
        wait_for_task_status(&state, task, "checked", Duration::from_secs(20));
    }
    for index in 1..=2 {
        let job = job_get(&state, &json!({ "id": index }));
        assert_eq!(job["status"], "succeeded", "{job}");
    }
    assert!(
        fake.log_text()
            .lines()
            .filter(|line| line.starts_with("run ") && line.ends_with("-implementer"))
            .count()
            >= 2,
        "same-repository tasks must share the local VM slots:\n{}",
        fake.log_text()
    );
    daemon.stop();
}

#[test]
fn automatically_runs_independent_repositories_concurrently() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("concurrent");
    let state = state_path(&temporary, "state");
    let first_path = temporary.path().join("first");
    let second_path = temporary.path().join("second");
    init_repository(&first_path);
    init_repository(&second_path);

    let daemon = Daemon::start(&state, &fake);
    let first_repository = register(&state, &first_path);
    let second_repository = register(&state, &second_path);
    let first_repository_id = first_repository["id"].as_i64().expect("repository id");
    let second_repository_id = second_repository["id"].as_i64().expect("repository id");
    configure(&state, first_repository_id, "true", 60);
    configure(&state, second_repository_id, "true", 60);
    let first = admit(
        &state,
        first_repository_id,
        &head_sha(&first_path),
        &["first"],
    );
    let second = admit(
        &state,
        second_repository_id,
        &head_sha(&second_path),
        &["second"],
    );

    let first = wait_for_task_status(&state, &first, "checked", Duration::from_secs(20));
    let second = wait_for_task_status(&state, &second, "checked", Duration::from_secs(20));
    assert_eq!(first["status"], "checked");
    assert_eq!(second["status"], "checked");
    daemon.stop();
}

#[test]
fn same_repository_tasks_use_both_code_job_slots_and_wait_at_the_cap() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start_with(&state, &fake, &["--max-concurrent-code-jobs", "2"], &[]);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let tasks = (0..3)
        .map(|index| {
            admit(
                &state,
                repository_id,
                &base_sha,
                &[&format!("task {index}")],
            )
        })
        .collect::<Vec<_>>();

    let implementer_runs = |fake: &Fake| {
        fake.log_text()
            .lines()
            .filter(|line| line.starts_with("run ") && line.ends_with("-implementer"))
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while implementer_runs(&fake) < 2 {
        assert!(
            Instant::now() < deadline,
            "two same-repository CodeJobs did not start:\n{}",
            fake.log_text()
        );
        thread::sleep(Duration::from_millis(25));
    }
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        implementer_runs(&fake),
        2,
        "a third same-repository CodeJob must wait at max_concurrent_code_jobs:\n{}",
        fake.log_text()
    );
    let third_id = tasks[2]["id"].as_i64().expect("third task id").to_string();
    let conflict = failure(&state, &["task", "run", &third_id]);
    assert!(
        conflict.contains("local CodeJob limit is reached"),
        "a synchronous run at the cap must report conflict: {conflict}"
    );
    assert_eq!(task_get(&state, &tasks[2])["status"], "admitted");

    fs::write(fake.data.join("release"), "").expect("release held implementers");
    for task in &tasks {
        wait_for_task_status(&state, task, "checked", Duration::from_secs(20));
    }
    daemon.stop();
}

#[test]
fn manual_follow_up_feedback_keeps_the_task_contract_and_job_history() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let daemon = Daemon::start_with(&state, &fake, MANUAL_DAEMON, &[]);
    let repository = register(&state, &repository_path)["id"]
        .as_i64()
        .expect("repository id");
    configure(&state, repository, "true", 60);
    let task = admit_with_checks(
        &state,
        repository,
        &head_sha(&repository_path),
        &["keep the implementation"],
        &["implementation=test -s implementation.txt".to_owned()],
    );
    let initial = run_task(&state, &task);
    let verified = &initial["task"];
    let id = task["id"].as_i64().expect("task id").to_string();
    let args = ["task", "run", &id, "--feedback", "Make a second change"];

    let before = fake.calls().len();
    let oversized = format!("{}é", "x".repeat(32 * 1024 - 1));
    let rejected = failure(&state, &["task", "run", &id, "--feedback", &oversized]);
    assert!(
        rejected.contains("feedback must be at most 32768 bytes"),
        "{rejected}"
    );
    assert_eq!(job_get_for_task(&state, &task), initial["job"]);
    assert_eq!(fake.calls().len(), before);

    fake.scenario("fail");
    let failure = run_json(&state, &args);
    assert_eq!(failure["task"], *verified);
    assert_eq!(failure["job"]["source_sha"], verified["candidate_sha"]);
    assert_eq!(failure["job"]["status"], "failed");
    assert!(
        failure["job"]["failure"]
            .as_str()
            .expect("failure")
            .contains("implementer failed")
    );
    assert_eq!(
        run_task(&state, &task),
        initial,
        "bare run returns verified evidence"
    );

    fake.scenario("hold_verify");
    let attempt = usine(&state, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run feedback");
    wait_for_file(
        &fake.data.join("verify-hold-started"),
        Duration::from_secs(10),
    );
    assert_eq!(
        task_get(&state, &task),
        *verified,
        "a frozen candidate still awaits verification"
    );
    assert_eq!(run_json(&state, &["task", "cancel", &id]), *verified);
    let cancelled = child_json(attempt);
    assert_eq!(cancelled["job"]["status"], "cancelled");
    assert_eq!(cancelled["job"]["cleanup_pending"], false);

    fake.scenario("commit");
    let retried = run_json(&state, &args);
    assert_eq!(retried["job"]["status"], "succeeded", "{}", retried["job"]);
    assert_eq!(retried["job"]["source_sha"], verified["candidate_sha"]);
    assert_ne!(retried["task"]["candidate_sha"], verified["candidate_sha"]);
    assert_eq!(
        retried["task"]["candidate_sha"],
        retried["job"]["candidate_sha"]
    );
    assert_eq!(retried["job"]["checks"], initial["job"]["checks"]);
    let mut expected = verified.clone();
    expected["candidate_sha"] = retried["job"]["candidate_sha"].clone();
    assert_eq!(retried["task"], expected);
    for completed in [&initial, &failure, &cancelled, &retried] {
        assert_eq!(job_get(&state, &completed["job"]), completed["job"]);
    }
    assert!(daemon.shutdown().success());
}

#[test]
fn manual_sync_refuses_bound_rebase_and_still_synchronizes_local_tasks() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let source = temporary.path().join("repository");
    init_repository(&source);
    let base = head_sha(&source);
    let remote_path = temporary.path().join("remote.git");
    let remote = remote_path.to_str().expect("remote path");
    git(&source, &["init", "-q", "--bare", remote]);
    git(&source, &["remote", "add", "origin", remote]);
    git(&source, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(
        &source,
        &[
            "config",
            &format!("url.{remote}.insteadOf"),
            "https://github.com/acme/widgets.git",
        ],
    );

    let daemon = Daemon::start_with(&state, &fake, MANUAL_DAEMON, &[]);
    let repository = register(&state, &source)["id"]
        .as_i64()
        .expect("repository");
    let repo = repository.to_string();
    configure(&state, repository, "test -s implementation.txt", 60);
    run_json(
        &state,
        &["repository", "update", &repo, "--base-branch", "main"],
    );
    let local = admit(&state, repository, &base, &["keep the implementation"]);
    let local_initial = run_task(&state, &local);
    assert!(local_initial["task"]["delivery"].is_null());

    configure_delivery(&state, repository, "acme", "widgets", "main");
    run_json(
        &state,
        &["repository", "update", &repo, "--merge-method", "rebase"],
    );
    let bound = admit(&state, repository, &base, &["keep the implementation"]);
    let verified = run_task(&state, &bound)["task"].clone();
    assert_eq!(verified["delivery"]["merge_method"], "rebase");
    let task_id = bound["id"].as_i64().expect("task ID");
    let id = task_id.to_string();

    git(
        &source,
        &[
            "-c",
            "user.name=Upstream Test",
            "-c",
            "user.email=upstream@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "advance target",
        ],
    );
    git(&source, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let upstream = head_sha(&source);

    let calls = fake.calls();
    for repository_method in ["rebase", "squash"] {
        run_json(
            &state,
            &[
                "repository",
                "update",
                &repo,
                "--merge-method",
                repository_method,
            ],
        );
        let diagnostic = failure(&state, &["task", "run", &id, "--sync-base"]);
        assert!(diagnostic.contains("merge-commit synchronization is not supported for a Task bound to merge_method: rebase"), "{diagnostic}");
        assert!(
            diagnostic.contains("fresh Task from the updated target branch"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("squash or merge for future Tasks"),
            "{diagnostic}"
        );
        assert_eq!(task_get(&state, &bound), verified);
        assert_eq!(fake.calls(), calls);
        let connection = store::open(&state).expect("database");
        assert_eq!(
            store::list_code_jobs(&connection, Some(task_id))
                .unwrap()
                .len(),
            1
        );
    }

    run_json(
        &state,
        &["repository", "update", &repo, "--merge-method", "rebase"],
    );
    let local_id = local["id"].as_i64().expect("task ID").to_string();
    let synced = run_json(&state, &["task", "run", &local_id, "--sync-base"]);
    assert_eq!(synced["job"]["status"], "succeeded", "{}", synced["job"]);
    assert_eq!(
        synced["job"]["source_sha"],
        local_initial["task"]["candidate_sha"]
    );
    assert_eq!(synced["job"]["sync_base_sha"], upstream);
    assert!(synced["task"]["delivery"].is_null());
    assert_eq!(
        fake.calls().len() - calls.len(),
        2,
        "a clean sync launches only the verifier and cleans up"
    );
    let candidate = synced["task"]["candidate_sha"].as_str().expect("candidate");
    git(
        &source,
        &["merge-base", "--is-ancestor", &upstream, candidate],
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn manual_follow_up_sync_uses_the_bound_pr_base_after_repository_defaults_change() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let source = temporary.path().join("repository");
    init_repository(&source);
    let base = head_sha(&source);
    let remote = temporary.path().join("remote.git");
    git(
        &source,
        &[
            "init",
            "-q",
            "--bare",
            remote.to_str().expect("remote path"),
        ],
    );
    git(
        &source,
        &[
            "remote",
            "add",
            "origin",
            remote.to_str().expect("remote path"),
        ],
    );
    git(&source, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(
        &source,
        &["push", "-q", "origin", "HEAD:refs/heads/alternate"],
    );
    let alias = format!("url.{}.insteadOf", remote.to_str().expect("remote path"));
    for url in [
        "https://github.com/acme/widgets.git",
        "https://github.com/acme/other.git",
    ] {
        git(&source, &["config", "--add", &alias, url]);
    }
    let daemon = Daemon::start_with(&state, &fake, MANUAL_DAEMON, &[]);
    let repository_id = register(&state, &source)["id"]
        .as_i64()
        .expect("repository id");
    configure(
        &state,
        repository_id,
        "test -s implementation.txt && ! grep -q '^<<<<<<<' implementation.txt",
        60,
    );
    configure_delivery(&state, repository_id, "acme", "widgets", "main");
    let task = admit(&state, repository_id, &base, &["keep the implementation"]);
    let initial = run_task(&state, &task);
    let task_id = task["id"].as_i64().expect("task id");
    let id = task_id.to_string();
    let published = initial["task"]["candidate_sha"]
        .as_str()
        .expect("published SHA")
        .to_owned();
    let branch = initial["task"]["branch"]
        .as_str()
        .expect("task branch")
        .to_owned();
    git(
        &source,
        &[
            "push",
            "-q",
            "origin",
            &format!("{published}:refs/heads/{branch}"),
        ],
    );
    let mut connection = store::open(&state).expect("fixture database");
    let mut pr = PullRequestFact {
        number: 12,
        url: "https://example.invalid/pull/12".to_owned(),
        state: "open".to_owned(),
        head_sha: published.clone(),
        head_ref: branch,
        base_branch: "main".to_owned(),
        base_sha: base.clone(),
        mergeable_state: None,
        merged: false,
        merge_commit_sha: None,
    };
    store::record_published_pull_request(&mut connection, task_id, &published, &pr)
        .expect("record the existing PR");
    configure_delivery(&state, repository_id, "acme", "other", "alternate");

    let mut prior = initial;
    for (file, expected_vm_calls) in [("upstream.txt", 2), ("implementation.txt", 4)] {
        fs::write(source.join(file), "upstream\n").expect("upstream change");
        git(&source, &["add", file]);
        git(
            &source,
            &[
                "-c",
                "user.name=Upstream Test",
                "-c",
                "user.email=upstream@example.invalid",
                "commit",
                "-qm",
                "advance registered target",
            ],
        );
        git(&source, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let upstream = head_sha(&source);
        let conflict = file == "implementation.txt";
        let merge = git_output(
            &source,
            &["merge-tree", "--write-tree", &published, &upstream],
        );
        assert_eq!(merge.status.code(), Some(i32::from(conflict)));
        pr.base_sha = upstream.clone();
        pr.mergeable_state = conflict.then(|| "dirty".to_owned());
        store::record_pull_request(&mut connection, task_id, &pr).expect("record PR mergeability");
        if conflict {
            let verified = task_get(&state, &task);
            fake.scenario("fail");
            let failed = run_json(&state, &["task", "run", &id, "--sync-base"]);
            assert_eq!(failed["task"], verified);
            assert_eq!(failed["job"]["status"], "failed");
            assert_eq!(failed["job"]["sync_base_sha"], upstream);
            assert!(
                failed["job"]["failure"]
                    .as_str()
                    .expect("failure")
                    .contains("implementer failed")
            );
            assert_eq!(job_get(&state, &failed["job"]), failed["job"]);
        }
        fake.scenario("resolve_sync");
        let before = fake.calls().len();
        let synced = run_json(&state, &["task", "run", &id, "--sync-base"]);
        assert_eq!(synced["job"]["status"], "succeeded", "{}", synced["job"]);
        assert_eq!(synced["job"]["source_sha"], prior["task"]["candidate_sha"]);
        assert_eq!(synced["job"]["sync_base_sha"], upstream);
        assert_eq!(synced["task"]["base_sha"], base);
        assert_eq!(synced["task"]["pr_number"], 12);
        assert_eq!(synced["task"]["published_sha"], published);
        assert_eq!(synced["task"]["delivery"]["base_branch"], "main");
        assert_eq!(
            synced["task"]["candidate_sha"],
            synced["job"]["candidate_sha"]
        );
        let checked = synced["task"]["candidate_sha"]
            .as_str()
            .expect("candidate SHA");
        git(
            &source,
            &["merge-base", "--is-ancestor", &upstream, checked],
        );
        git(&source, &["merge-tree", "--write-tree", checked, &upstream]);
        git(
            &source,
            &[
                "merge-base",
                "--is-ancestor",
                prior["task"]["candidate_sha"]
                    .as_str()
                    .expect("prior candidate SHA"),
                checked,
            ],
        );
        assert_eq!(fake.calls().len() - before, expected_vm_calls);
        prior = synced;
    }
    assert!(daemon.shutdown().success());
}

#[test]
fn manual_follow_up_verify_rejects_a_moving_head_and_adopts_on_explicit_retry() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let fixture = prepare_adoption(
        &temporary,
        "test -f external.txt",
        "grep -qx 'independently pushed' external.txt",
        usine::daemon::DaemonMode::Manual,
    );
    let daemon = Daemon::start_with(&fixture.state, &fake, MANUAL_DAEMON, &[]);
    let id = fixture.task_id.to_string();
    let verified = run_json(&fixture.state, &["task", "get", &id]);
    let args = ["task", "verify", &id, "--sha", &fixture.external];
    let rejected = failure(
        &fixture.state,
        &["task", "verify", &id, "--sha", &fixture.base],
    );
    assert!(rejected.contains("observed external head"), "{rejected}");
    assert!(fake.calls().is_empty());

    fake.scenario("hold_verify");
    let attempt = usine(&fixture.state, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("verify external head");
    wait_for_file(
        &fake.data.join("verify-hold-started"),
        Duration::from_secs(10),
    );
    assert_eq!(task_get(&fixture.state, &verified), verified);
    let branch = format!("refs/heads/{}", fixture.branch);
    git(
        &fixture.remote_path,
        &["update-ref", &branch, &fixture.base, &fixture.external],
    );
    fs::write(fake.data.join("release"), "").expect("release verifier");
    let failed = child_json(attempt);
    assert_eq!(failed["job"]["status"], "failed", "{}", failed["job"]);
    assert_eq!(failed["job"]["checks"][1]["status"], "passed");
    assert!(
        failed["job"]["failure"]
            .as_str()
            .expect("failure")
            .contains("stale")
    );
    assert_eq!(failed["task"], verified);

    let stale = failure(&fixture.state, &args);
    assert!(stale.contains("stale"), "{stale}");
    assert_eq!(job_get_for_task(&fixture.state, &verified), failed["job"]);
    git(
        &fixture.remote_path,
        &["update-ref", &branch, &fixture.external, &fixture.base],
    );
    fake.scenario("commit");
    let adopted = run_json(&fixture.state, &args);
    assert_eq!(adopted["job"]["status"], "succeeded", "{}", adopted["job"]);
    assert_eq!(adopted["job"]["candidate_sha"], fixture.external);
    assert_eq!(adopted["job"]["checks"][1]["status"], "passed");
    assert_eq!(adopted["task"]["candidate_sha"], fixture.external);
    assert_eq!(adopted["task"]["published_sha"], fixture.external);
    assert_eq!(adopted["task"]["pr_number"], verified["pr_number"]);
    assert_eq!(adopted["task"]["branch"], verified["branch"]);
    assert_eq!(
        fake.calls(),
        [
            adoption_calls(&fake, &failed["job"]),
            adoption_calls(&fake, &adopted["job"])
        ]
        .concat()
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn manual_daemon_runs_on_request_and_recovers_interrupted_work() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);
    let start = || {
        Daemon::start_with(
            &state,
            &fake,
            &["--mode", "manual", "--max-concurrent-code-jobs", "1"],
            &[],
        )
    };
    let hold_started = fake.data.join("hold-started");

    let daemon = start();
    assert_eq!(run_json(&state, &["daemon", "status"])["mode"], "manual");
    let repository_id = register(&state, &repository_path)["id"]
        .as_i64()
        .expect("repository id");
    configure(&state, repository_id, "true", 60);
    let first = admit(&state, repository_id, &base_sha, &["cancel active work"]);
    let second = admit(
        &state,
        repository_id,
        &base_sha,
        &["resume interrupted work"],
    );
    thread::sleep(Duration::from_millis(300));
    for task in [&first, &second] {
        assert_eq!(task_get(&state, task)["status"], "admitted");
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());

    let first_run = spawn_task_run(&state, &first);
    wait_for_file(&hold_started, Duration::from_secs(10));
    let second_id = second["id"].as_i64().expect("task id").to_string();
    let conflict = failure(&state, &["task", "run", &second_id]);
    assert!(
        conflict.contains("local CodeJob limit is reached"),
        "{conflict}"
    );
    let first_id = first["id"].as_i64().expect("task id").to_string();
    let cancelled = run_json(&state, &["task", "cancel", &first_id]);
    assert_eq!(cancelled["status"], "cancelled");
    let job = child_json(first_run)["job"].clone();
    assert_eq!(job["status"], "cancelled");
    assert_eq!(job["cleanup_pending"], false);
    assert_only_implementer_vm(&job, &fake.calls());
    assert_eq!(task_get(&state, &second)["status"], "admitted");
    assert!(failure(&state, &["job", "get", "--task", &second_id]).contains("has no CodeJob"));

    fs::remove_file(&hold_started).expect("clear hold marker");
    let prior_calls = fake.calls().len();
    let second_run = spawn_task_run(&state, &second);
    wait_for_file(&hold_started, Duration::from_secs(10));
    assert!(daemon.shutdown().success());
    let job = child_json(second_run)["job"].clone();
    assert_eq!(job["status"], "interrupted");
    assert_eq!(job["cleanup_pending"], false);
    assert_only_implementer_vm(&job, &fake.calls()[prior_calls..]);

    let daemon = start();
    fs::remove_file(&hold_started).expect("clear hold marker");
    let interrupted_run = spawn_task_run(&state, &second);
    wait_for_file(&hold_started, Duration::from_secs(10));
    let job = job_get_for_task(&state, &second);
    assert_eq!(job["status"], "running");
    daemon.stop();
    failure_output(
        interrupted_run
            .wait_with_output()
            .expect("wait for task run"),
    );
    fs::write(fake.data.join("release"), b"").expect("release the interrupted run");
    fake.scenario("commit");

    let prior_calls = fake.calls().len();
    let daemon = start();
    let recovered = job_get_for_task(&state, &second);
    assert_eq!(recovered["id"], job["id"]);
    assert_eq!(recovered["status"], "interrupted");
    assert_eq!(recovered["cleanup_pending"], false);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(task_get(&state, &second)["status"], "admitted");
    assert_eq!(
        fake.calls()[prior_calls..],
        ["implementer_vm", "verifier_vm"]
            .map(|key| { format!("rm {}", job[key].as_str().expect("recorded VM name")) })
    );

    let completed = run_task(&state, &second);
    assert_ne!(completed["job"]["id"], recovered["id"]);
    assert_eq!(completed["job"]["status"], "succeeded");
    assert_eq!(completed["task"]["status"], "checked");
    assert!(daemon.shutdown().success());
}

#[test]
fn manual_daemon_leaves_github_observation_to_auto_mode() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);
    let environment = [
        ("HTTPS_PROXY", "http://127.0.0.1:0"),
        ("https_proxy", "http://127.0.0.1:0"),
        ("NO_PROXY", ""),
        ("no_proxy", ""),
        ("USINE_GITHUB_POLL_SECONDS", "1"),
    ];
    let daemon = Daemon::start_with(&state, &fake, MANUAL_DAEMON, &environment);
    let repository_id = register(&state, &repository_path)["id"]
        .as_i64()
        .expect("repository id");
    configure(&state, repository_id, "true", 60);
    configure_delivery(&state, repository_id, "acme", "widgets", "main");
    let task = admit(
        &state,
        repository_id,
        &base_sha,
        &["observe the pull request"],
    );
    let checked = run_task(&state, &task)["task"].clone();
    let task_id = checked["id"].as_i64().expect("task id");
    let candidate = checked["candidate_sha"].as_str().expect("candidate SHA");
    let branch = checked["branch"].as_str().expect("task branch");
    assert!(daemon.shutdown().success());

    let mut connection = store::open(&state).expect("database");
    store::record_published_pull_request(
        &mut connection,
        task_id,
        candidate,
        &PullRequestFact {
            number: 12,
            url: "https://example.invalid/pull/12".to_owned(),
            state: "open".to_owned(),
            head_sha: candidate.to_owned(),
            head_ref: branch.to_owned(),
            base_branch: "main".to_owned(),
            base_sha,
            mergeable_state: None,
            merged: false,
            merge_commit_sha: None,
        },
    )
    .expect("record pull request");
    let merge = store::start_delivery_job(
        &mut connection,
        repository_id,
        task_id,
        DeliveryJobKind::Merge,
        candidate,
        Some(12),
    )
    .expect("start merge job");
    store::dispatch_delivery_job(&mut connection, merge.id).expect("record merge dispatch");
    drop(connection);

    let poll = format!("cannot observe task {task_id} pull request #12");
    let recover = format!("merge outcome for task {task_id} remains unknown");
    let daemon = Daemon::start_with(&state, &fake, MANUAL_DAEMON, &environment);
    thread::sleep(Duration::from_millis(1200));
    let log = daemon.log_text();
    assert!(!log.contains(&recover), "{log}");
    assert!(!log.contains(&poll), "{log}");
    assert!(daemon.shutdown().success());

    let daemon = Daemon::start_with(&state, &fake, &[], &environment);
    assert_eq!(run_json(&state, &["daemon", "status"])["mode"], "auto");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = daemon.log_text();
        if log.contains(&recover) && log.contains(&poll) {
            break;
        }
        assert!(Instant::now() < deadline, "{log}");
        thread::sleep(Duration::from_millis(25));
    }
    assert!(daemon.shutdown().success());
}

#[test]
fn preflight_failure_does_not_block_later_queued_tasks() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("commit");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let rejected = admit(
        &state,
        repository_id,
        "0123456789abcdef0123456789abcdef01234567",
        &["rejected"],
    );
    let accepted = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["accepted"],
    );

    let rejected = wait_for_task_status(&state, &rejected, "failed", Duration::from_secs(10));
    assert!(
        rejected["failure"]
            .as_str()
            .expect("failure")
            .contains("is not a commit"),
        "{rejected}"
    );
    let accepted = wait_for_task_status(&state, &accepted, "checked", Duration::from_secs(10));
    assert_eq!(accepted["status"], "checked");
    let job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(job["task_id"], accepted["id"]);
    assert_eq!(job["status"], "succeeded");
    daemon.stop();
}

#[test]
fn cancels_active_implementation_and_advances_the_queue() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));

    let queued = admit(&state, repository_id, &base_sha, &["queued"]);
    let queued_id = queued["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &queued_id])["status"],
        "cancelled"
    );

    let first_id = first["id"].as_i64().expect("task id").to_string();
    let cancelled = run_json(&state, &["task", "cancel", &first_id]);
    assert_eq!(cancelled["status"], "cancelled");
    let job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(job["status"], "cancelled", "{job}");
    assert_eq!(job["cleanup_pending"], false, "{job}");
    assert_eq!(job["task_id"], first["id"]);
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        fake.calls(),
        vec![format!("run {implementer}"), format!("rm {implementer}"),],
        "cancellation must stop and remove only the active implementer VM"
    );
    assert!(
        !fake.log_text().contains(&format!("run {verifier}")),
        "verification must not start after cancellation"
    );
    assert!(failure(&state, &["job", "get", "2"]).contains("does not exist"));

    fake.scenario("commit");
    let next = admit(&state, repository_id, &base_sha, &["next"]);
    let next = wait_for_task_status(&state, &next, "checked", Duration::from_secs(10));
    assert_eq!(next["status"], "checked");
    assert_eq!(
        task_get(&state, &queued)["status"],
        "cancelled",
        "a queued cancellation must stay terminal"
    );
    daemon.stop();
}

#[test]
fn abandoning_a_campaign_removes_its_active_vm_and_blocks_dependent_work() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let proposals = write_proposals(
        temporary.path(),
        "abandon.json",
        json!([
            {
                "key": "root",
                "repository_id": repository_id,
                "base_sha": base_sha,
            },
            {
                "key": "child",
                "repository_id": repository_id,
                "base_sha": base_sha,
                "depends_on": ["root"],
            },
            {
                "key": "other",
                "repository_id": repository_id,
                "base_sha": base_sha,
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
            &base_sha,
            "--goal",
            "abandon an active campaign",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id = campaign["id"].as_i64().expect("campaign id");
    let root = wait_for_campaign_proposal(
        &state,
        campaign_id,
        "root",
        |proposal| proposal["task_id"].is_number(),
        Duration::from_secs(10),
    );
    let root_task = root["task_id"].as_i64().expect("root task id");
    let other = wait_for_campaign_proposal(
        &state,
        campaign_id,
        "other",
        |proposal| proposal["task_id"].is_number(),
        Duration::from_secs(10),
    );
    let other_task = other["task_id"].as_i64().expect("other task id");
    let deadline = Instant::now() + Duration::from_secs(10);
    while fake
        .log_text()
        .lines()
        .filter(|line| line.starts_with("run ") && line.ends_with("-implementer"))
        .count()
        < 2
    {
        assert!(
            Instant::now() < deadline,
            "both active campaign implementers did not start:\n{}",
            fake.log_text()
        );
        thread::sleep(Duration::from_millis(25));
    }
    let jobs = [
        job_get_for_task(&state, &json!({ "id": root_task })),
        job_get_for_task(&state, &json!({ "id": other_task })),
    ];
    let job_ids = jobs
        .iter()
        .map(|job| job["id"].as_i64().expect("job id"))
        .collect::<Vec<_>>();
    for job in &jobs {
        assert_eq!(job["status"], json!("running"), "{job}");
    }
    let implementers = jobs
        .iter()
        .map(|job| {
            job["implementer_vm"]
                .as_str()
                .expect("implementer VM")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let verifiers = jobs
        .iter()
        .map(|job| job["verifier_vm"].as_str().expect("verifier VM").to_owned())
        .collect::<Vec<_>>();

    let abandoned = run_json(&state, &["campaign", "abandon", &campaign_id.to_string()]);
    assert_eq!(abandoned["status"], json!("abandoned"));
    assert_eq!(abandoned["proposals"][0]["task_status"], json!("cancelled"));
    assert!(
        abandoned["proposals"][1]["task_id"].is_null(),
        "abandonment must not release dependent work"
    );
    assert_eq!(abandoned["proposals"][2]["task_status"], json!("cancelled"));
    for id in &job_ids {
        let job = job_get(&state, &json!({ "id": id }));
        assert_eq!(job["status"], json!("cancelled"), "{job}");
        assert_eq!(job["cleanup_pending"], json!(false), "{job}");
    }
    let calls = fake.calls();
    assert_eq!(
        calls.len(),
        implementers.len() * 2,
        "abandonment must remove every active implementer VM: {calls:?}"
    );
    for implementer in &implementers {
        assert!(
            calls.contains(&format!("run {implementer}")),
            "the active implementer must have run: {calls:?}"
        );
        assert!(
            calls.contains(&format!("rm {implementer}")),
            "abandonment must remove {implementer}: {calls:?}"
        );
    }
    for verifier in &verifiers {
        assert!(
            !fake.log_text().contains(&format!("run {verifier}")),
            "verification must not start after abandonment"
        );
    }

    let run = failure(&state, &["task", "run", &root_task.to_string()]);
    assert!(run.contains("cancelled"), "{run}");
    let checkpoint = failure(
        &state,
        &["campaign", "checkpoint", &campaign_id.to_string()],
    );
    assert!(checkpoint.contains("abandoned"), "{checkpoint}");
    assert_eq!(
        task_get(&state, &json!({ "id": root_task }))["status"],
        json!("cancelled")
    );
    assert_eq!(
        task_get(&state, &json!({ "id": other_task }))["status"],
        json!("cancelled"),
        "queued campaign work must not start after abandonment"
    );

    assert!(daemon.shutdown().success());
    let calls = fake.calls();
    let daemon = Daemon::start(&state, &fake);
    let persisted = campaign_get(&state, campaign_id);
    assert_eq!(persisted["status"], json!("abandoned"));
    assert!(persisted["proposals"][1]["task_id"].is_null());
    assert_eq!(
        fake.calls(),
        calls,
        "a restarted daemon must not resume abandoned campaign work"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn campaign_abandonment_signals_every_active_run_before_waiting_for_cleanup() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let first_path = temporary.path().join("first");
    let second_path = temporary.path().join("second");
    init_repository(&first_path);
    init_repository(&second_path);
    let first_base = head_sha(&first_path);
    let second_base = head_sha(&second_path);

    let daemon = Daemon::start(&state, &fake);
    let first = register(&state, &first_path);
    let second = register(&state, &second_path);
    let first_id = first["id"].as_i64().expect("first repository id");
    let second_id = second["id"].as_i64().expect("second repository id");
    configure(&state, first_id, "true", 60);
    configure(&state, second_id, "true", 60);
    let proposals = write_proposals(
        temporary.path(),
        "parallel-abandon.json",
        json!([
            {
                "key": "first",
                "repository_id": first_id,
                "base_sha": first_base,
            },
            {
                "key": "second",
                "repository_id": second_id,
                "base_sha": second_base,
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
            "abandon parallel active work",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id = campaign["id"].as_i64().expect("campaign id");
    for key in ["first", "second"] {
        wait_for_campaign_proposal(
            &state,
            campaign_id,
            key,
            |proposal| proposal["task_id"].is_number(),
            Duration::from_secs(10),
        );
    }
    wait_for_run_count(&fake, 2, Duration::from_secs(10));
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|call| call.starts_with("run ") && call.ends_with("-implementer"))
            .count(),
        2,
        "both repositories must hold an active implementer VM:\n{}",
        fake.log_text()
    );

    fs::write(fake.data.join("cleanup-stall"), b"").expect("stall cleanup");
    let abandon = usine(&state, &["campaign", "abandon", &campaign_id.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn campaign abandon");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let removals = fake
            .calls()
            .iter()
            .filter(|call| call.starts_with("rm "))
            .count();
        if removals >= 2 {
            break;
        }
        if Instant::now() >= deadline {
            fs::write(fake.data.join("cleanup-release"), b"").expect("release cleanup");
            panic!(
                "abandonment awaited one cleanup before signalling the other run:\n{}",
                fake.log_text()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    fs::write(fake.data.join("cleanup-release"), b"").expect("release cleanup");
    let abandoned = success(abandon.wait_with_output().expect("wait for abandon"));
    assert_eq!(abandoned["status"], json!("abandoned"));
    assert!(
        abandoned["proposals"]
            .as_array()
            .expect("proposals")
            .iter()
            .all(|proposal| proposal["task_status"] == "cancelled"),
        "{abandoned}"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn cancels_active_verification_and_advances_the_queue() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold_verify");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    wait_for_file(
        &fake.data.join("verify-hold-started"),
        Duration::from_secs(10),
    );

    let first_id = first["id"].as_i64().expect("task id").to_string();
    let cancelled = run_json(&state, &["task", "cancel", &first_id]);
    assert_eq!(cancelled["status"], "cancelled");
    let job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(job["status"], "cancelled", "{job}");
    assert_eq!(job["checks"].as_array().expect("checks").len(), 0);
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        fake.calls(),
        vec![
            format!("run {implementer}"),
            format!("rm {implementer}"),
            format!("run {verifier}"),
            format!("rm {verifier}"),
        ],
        "cancellation must stop and remove the active verifier VM"
    );

    fake.scenario("commit");
    let next = admit(&state, repository_id, &base_sha, &["next"]);
    wait_for_task_status(&state, &next, "checked", Duration::from_secs(10));
    daemon.stop();
}

#[test]
fn cleanup_failure_halts_subsequent_runs_on_the_repository() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold_cleanup_fails");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));

    let first_id = first["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &first_id])["status"],
        "cancelled"
    );
    let job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(job["status"], "cancelled", "{job}");
    assert_eq!(
        job["cleanup_pending"], true,
        "a failed removal must stay durable: {job}"
    );

    fake.scenario("commit");
    let blocked = admit(&state, repository_id, &base_sha, &["blocked"]);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        task_get(&state, &blocked)["status"],
        "admitted",
        "an uncleaned VM must halt later work on that repository"
    );
    assert!(failure(&state, &["job", "get", "2"]).contains("does not exist"));
    assert_cleanup_blocks_task_run(&state, &blocked);
    assert_eq!(task_get(&state, &blocked)["status"], "admitted");
    daemon.stop();
}

#[test]
fn operator_retries_pending_cleanup_after_failures_and_resumes_blocked_work() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold_cleanup_fails");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));

    let first_id = first["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &first_id])["status"],
        "cancelled"
    );
    let owner_job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(owner_job["status"], "cancelled", "{owner_job}");
    assert_eq!(owner_job["cleanup_pending"], true, "{owner_job}");
    let owner_vms = ["implementer_vm", "verifier_vm"]
        .iter()
        .filter_map(|field| owner_job[*field].as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();

    let blocked = admit(&state, repository_id, &base_sha, &["blocked"]);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(task_get(&state, &blocked)["status"], "admitted");

    let lock_path = repository_path.join(".git").join("usine-codejob.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("repository lock");
    FileExt::try_lock_exclusive(&lock).expect("hold repository lock");
    let repository_id_text = repository_id.to_string();
    let conflict = failure(&state, &["repository", "cleanup", &repository_id_text]);
    assert!(
        conflict.contains("busy with cleanup or recovery"),
        "{conflict}"
    );
    assert_eq!(
        job_get(&state, &json!({ "id": 1 }))["cleanup_pending"],
        true,
        "cleanup must not clear pending state without the repository lock"
    );
    drop(lock);

    let removal_failure = failure(&state, &["repository", "cleanup", &repository_id_text]);
    assert!(
        removal_failure.contains("cannot remove pending CodeJob 1 VM"),
        "{removal_failure}"
    );
    assert_eq!(
        job_get(&state, &json!({ "id": 1 }))["cleanup_pending"],
        true,
        "a failed retry must keep the repository blocked"
    );

    fake.scenario("commit");
    let calls_before_retry = fake.calls();
    let recovered = run_json(&state, &["repository", "cleanup", &repository_id_text]);
    let recovered_jobs = recovered.as_array().expect("recovered jobs");
    assert_eq!(recovered_jobs.len(), 1, "{recovered}");
    assert_eq!(recovered_jobs[0]["id"], 1);
    assert_eq!(recovered_jobs[0]["cleanup_pending"], false);
    let retry_removals = fake
        .calls()
        .into_iter()
        .skip(calls_before_retry.len())
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    for vm in &owner_vms {
        assert!(
            retry_removals.contains(&format!("rm {vm}")),
            "the retry must remove the exact recorded VM {vm}: {retry_removals:?}"
        );
    }

    let blocked = wait_for_task_status(&state, &blocked, "checked", Duration::from_secs(10));
    assert_eq!(blocked["status"], "checked");
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn treats_an_exact_missing_vm_as_cleaned_while_a_real_failure_still_blocks() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("verifier_remove_fails");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let first = admit(&state, repository_id, &base_sha, &["first"]);
    let result = run_task(&state, &first);
    let job = result["job"].clone();
    assert_eq!(result["task"]["status"], "failed", "{job}");
    assert_eq!(job["status"], "failed", "{job}");
    assert_eq!(job["cleanup_pending"], true, "{job}");
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert_eq!(
        fake.calls(),
        vec![
            format!("run {implementer}"),
            format!("rm {implementer}"),
            format!("run {verifier}"),
            format!("rm {verifier}"),
        ],
        "the implementer removal must succeed before the verifier removal fails"
    );

    let repository_id_text = repository_id.to_string();
    fake.scenario("implementer_absent_verifier_remove_fails");
    let calls_before_retry = fake.calls();
    let retry_failure = failure(&state, &["repository", "cleanup", &repository_id_text]);
    assert!(
        retry_failure.contains("verifier removal failed"),
        "{retry_failure}"
    );
    assert!(
        !retry_failure.contains("sandbox not found"),
        "an exact absent VM must not be reported as a cleanup failure: {retry_failure}"
    );
    assert_eq!(
        job_get(&state, &json!({ "id": 1 }))["cleanup_pending"],
        true,
        "the still-failing verifier VM must keep the repository blocked"
    );
    let retry_calls = fake
        .calls()
        .into_iter()
        .skip(calls_before_retry.len())
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    assert_eq!(
        retry_calls,
        vec![format!("rm {implementer}"), format!("rm {verifier}")],
        "the retry must attempt both exact recorded names"
    );

    fake.scenario("implementer_absent");
    let recovered = run_json(&state, &["repository", "cleanup", &repository_id_text]);
    let recovered_jobs = recovered.as_array().expect("recovered jobs");
    assert_eq!(recovered_jobs.len(), 1, "{recovered}");
    assert_eq!(recovered_jobs[0]["cleanup_pending"], false, "{recovered}");

    let next = admit(&state, repository_id, &base_sha, &["next"]);
    let next = wait_for_task_status(&state, &next, "checked", Duration::from_secs(10));
    assert_eq!(next["status"], "checked");
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn graceful_shutdown_interrupts_active_work_and_resumes_after_restart() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(&state, repository_id, &base_sha, &["resume"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    let job = job_get(&state, &json!({ "id": 1 }));
    let implementer = job["implementer_vm"].as_str().expect("implementer VM");

    assert!(
        daemon.shutdown().success(),
        "SIGTERM must finish interruption cleanup"
    );
    assert_eq!(
        fake.calls(),
        vec![format!("run {implementer}"), format!("rm {implementer}"),]
    );

    fs::remove_file(fake.data.join("hold-started")).expect("clear hold marker");
    let daemon = Daemon::start(&state, &fake);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    let first_job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(first_job["status"], "interrupted", "{first_job}");
    assert_eq!(first_job["cleanup_pending"], false, "{first_job}");
    assert_eq!(
        task_get(&state, &task)["status"],
        "admitted",
        "the interrupted Task must be retried after restart"
    );

    fs::write(fake.data.join("release"), b"").expect("release resumed run");
    let checked = wait_for_task_status(&state, &task, "checked", Duration::from_secs(10));
    assert_eq!(checked["status"], "checked");
    let first_job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(first_job["status"], "interrupted");
    let resumed = job_get(&state, &json!({ "id": 2 }));
    assert_eq!(resumed["status"], "succeeded");
    daemon.stop();
}

#[test]
fn restart_recovery_removes_only_its_recorded_vms_and_resumes_work() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let first_state = state_path(&temporary, "state-first");
    let second_state = state_path(&temporary, "state-second");
    let first_path = temporary.path().join("first");
    let second_path = temporary.path().join("second");
    init_repository(&first_path);
    init_repository(&second_path);
    let first_sha = head_sha(&first_path);
    let second_sha = head_sha(&second_path);

    let first_daemon = Daemon::start(&first_state, &fake);
    let first_repository = register(&first_state, &first_path);
    let first_repository_id = first_repository["id"].as_i64().expect("repository id");
    configure(&first_state, first_repository_id, "true", 60);
    let first_task = admit(&first_state, first_repository_id, &first_sha, &["first"]);

    let second_daemon = Daemon::start(&second_state, &fake);
    let second_repository = register(&second_state, &second_path);
    let second_repository_id = second_repository["id"].as_i64().expect("repository id");
    configure(&second_state, second_repository_id, "true", 60);
    let second_task = admit(
        &second_state,
        second_repository_id,
        &second_sha,
        &["second"],
    );

    wait_for_run_count(&fake, 2, Duration::from_secs(10));
    let first_job = job_get(&first_state, &json!({ "id": 1 }));
    let second_job = job_get(&second_state, &json!({ "id": 1 }));
    let first_implementer = first_job["implementer_vm"]
        .as_str()
        .expect("implementer VM");
    let first_verifier = first_job["verifier_vm"].as_str().expect("verifier VM");
    let second_implementer = second_job["implementer_vm"]
        .as_str()
        .expect("implementer VM");
    let second_verifier = second_job["verifier_vm"].as_str().expect("verifier VM");
    assert_ne!(first_implementer, second_implementer);

    first_daemon.stop();
    second_daemon.stop();
    fs::write(fake.data.join("release"), b"").expect("release interrupted runs");
    fake.scenario("commit");

    let first_daemon = Daemon::start(&first_state, &fake);
    let first_task = wait_for_task_status(
        &first_state,
        &first_task,
        "checked",
        Duration::from_secs(10),
    );
    assert_eq!(first_task["status"], "checked");
    assert_eq!(
        job_get(&first_state, &json!({ "id": 1 }))["status"],
        "interrupted"
    );
    let removed = fake
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    assert!(
        removed.contains(&format!("rm {first_implementer}")),
        "{removed:?}"
    );
    assert!(
        removed.contains(&format!("rm {first_verifier}")),
        "{removed:?}"
    );
    assert!(
        !removed.contains(&format!("rm {second_implementer}")),
        "another state directory's VM must not be removed: {removed:?}"
    );
    assert!(
        !removed.contains(&format!("rm {second_verifier}")),
        "another state directory's VM must not be removed: {removed:?}"
    );

    let second_daemon = Daemon::start(&second_state, &fake);
    let second_task = wait_for_task_status(
        &second_state,
        &second_task,
        "checked",
        Duration::from_secs(10),
    );
    assert_eq!(second_task["status"], "checked");
    assert_eq!(
        job_get(&second_state, &json!({ "id": 1 }))["status"],
        "interrupted"
    );
    let removed = fake
        .calls()
        .into_iter()
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    assert!(
        removed.contains(&format!("rm {second_implementer}")),
        "{removed:?}"
    );
    assert!(
        removed.contains(&format!("rm {second_verifier}")),
        "{removed:?}"
    );

    first_daemon.stop();
    second_daemon.stop();
}

#[test]
fn cleanup_pending_is_scoped_to_the_owning_state_directory() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold_cleanup_fails");
    let owner_state = state_path(&temporary, "state-owner");
    let other_state = state_path(&temporary, "state-other");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let owner_daemon = Daemon::start(&owner_state, &fake);
    let repository = register(&owner_state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&owner_state, repository_id, "true", 60);
    let owner_task = admit(&owner_state, repository_id, &base_sha, &["owner"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    let owner_task_id = owner_task["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&owner_state, &["task", "cancel", &owner_task_id])["status"],
        "cancelled"
    );
    let owner_job = job_get(&owner_state, &json!({ "id": 1 }));
    assert_eq!(owner_job["cleanup_pending"], true, "{owner_job}");
    let owner_vms = ["implementer_vm", "verifier_vm"]
        .iter()
        .filter_map(|field| owner_job[*field].as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(!owner_vms.is_empty(), "{owner_job}");

    let owner_blocked = admit(&owner_state, repository_id, &base_sha, &["owner blocked"]);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(task_get(&owner_state, &owner_blocked)["status"], "admitted");
    assert!(failure(&owner_state, &["job", "get", "2"]).contains("does not exist"));
    assert_cleanup_blocks_task_run(&owner_state, &owner_blocked);

    owner_daemon.stop();
    fake.scenario("commit");
    let calls_before_other = fake.calls();
    let other_daemon = Daemon::start(&other_state, &fake);
    let other_repository = register(&other_state, &repository_path);
    let other_repository_id = other_repository["id"].as_i64().expect("repository id");
    configure(&other_state, other_repository_id, "true", 60);
    let other_task = admit(
        &other_state,
        other_repository_id,
        &base_sha,
        &["other state"],
    );
    let other_task = wait_for_task_status(
        &other_state,
        &other_task,
        "checked",
        Duration::from_secs(20),
    );
    assert_eq!(other_task["status"], "checked");
    assert_eq!(
        job_get(&other_state, &json!({ "id": 1 }))["status"],
        "succeeded"
    );
    let other_removals = fake
        .calls()
        .into_iter()
        .skip(calls_before_other.len())
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    for vm in &owner_vms {
        assert!(
            !other_removals.contains(&format!("rm {vm}")),
            "another state must not remove this state's VMs: {other_removals:?}"
        );
    }

    let owner_daemon = Daemon::start(&owner_state, &fake);
    let owner_blocked = wait_for_task_status(
        &owner_state,
        &owner_blocked,
        "checked",
        Duration::from_secs(20),
    );
    assert_eq!(owner_blocked["status"], "checked");
    let recovered_job = job_get(&owner_state, &json!({ "id": 1 }));
    assert_eq!(recovered_job["status"], "cancelled");
    assert_eq!(recovered_job["cleanup_pending"], false, "{recovered_job}");
    assert_eq!(
        job_get(&owner_state, &json!({ "id": 2 }))["status"],
        "succeeded"
    );
    for vm in &owner_vms {
        assert!(
            fake.calls().contains(&format!("rm {vm}")),
            "the owning state must remove its exact VM {vm}"
        );
    }

    owner_daemon.stop();
    other_daemon.stop();
}

#[test]
fn abrupt_exit_releases_cross_state_work_while_owner_cleans_its_exact_vms() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold");
    let owner_state = state_path(&temporary, "state-owner");
    let other_state = state_path(&temporary, "state-other");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base_sha = head_sha(&repository_path);

    let owner_daemon = Daemon::start(&owner_state, &fake);
    let repository = register(&owner_state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&owner_state, repository_id, "true", 60);
    let owner_task = admit(&owner_state, repository_id, &base_sha, &["owner"]);
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    let owner_job = job_get(&owner_state, &json!({ "id": 1 }));
    assert_eq!(owner_job["status"], "running", "{owner_job}");
    let owner_vms = ["implementer_vm", "verifier_vm"]
        .iter()
        .filter_map(|field| owner_job[*field].as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(!owner_vms.is_empty(), "{owner_job}");

    owner_daemon.stop();

    fake.scenario("commit");
    let calls_before_other = fake.calls();
    let other_daemon = Daemon::start(&other_state, &fake);
    let other_repository = register(&other_state, &repository_path);
    let other_repository_id = other_repository["id"].as_i64().expect("repository id");
    configure(&other_state, other_repository_id, "true", 60);
    let other_task = admit(
        &other_state,
        other_repository_id,
        &base_sha,
        &["other state"],
    );
    let other_task = wait_for_task_status(
        &other_state,
        &other_task,
        "checked",
        Duration::from_secs(20),
    );
    assert_eq!(other_task["status"], "checked");
    assert_eq!(
        job_get(&other_state, &json!({ "id": 1 }))["status"],
        "succeeded"
    );
    let other_removals = fake
        .calls()
        .into_iter()
        .skip(calls_before_other.len())
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    for vm in &owner_vms {
        assert!(
            !other_removals.contains(&format!("rm {vm}")),
            "another state must not remove this state's VMs: {other_removals:?}"
        );
    }

    fs::write(fake.data.join("release"), b"").expect("release interrupted run");
    let calls_before_owner = fake.calls();
    let owner_daemon = Daemon::start(&owner_state, &fake);
    let owner_task = wait_for_task_status(
        &owner_state,
        &owner_task,
        "checked",
        Duration::from_secs(20),
    );
    assert_eq!(owner_task["status"], "checked");
    let interrupted_job = job_get(&owner_state, &json!({ "id": 1 }));
    assert_eq!(interrupted_job["status"], "interrupted");
    assert_eq!(
        interrupted_job["cleanup_pending"], false,
        "{interrupted_job}"
    );
    let owner_removals = fake
        .calls()
        .into_iter()
        .skip(calls_before_owner.len())
        .filter(|call| call.starts_with("rm "))
        .collect::<Vec<_>>();
    for vm in &owner_vms {
        assert!(
            owner_removals.contains(&format!("rm {vm}")),
            "the owning state must remove its exact VM {vm}: {owner_removals:?}"
        );
    }
    assert_eq!(
        job_get(&other_state, &json!({ "id": 1 }))["status"],
        "succeeded"
    );

    owner_daemon.stop();
    other_daemon.stop();
}

#[test]
fn cancels_during_slow_implementer_export_before_vm_launch() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("delayed_bundle_export");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["cancelled before VM"],
    );
    wait_for_file(
        &fake.data.join("git-bundle-delay-started"),
        Duration::from_secs(10),
    );

    let id = task["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &id])["status"],
        "cancelled"
    );
    let job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(job["status"], "cancelled", "{job}");
    assert_eq!(job["cleanup_pending"], false, "{job}");
    assert!(job["candidate_sha"].is_null(), "{job}");
    assert!(job["checks"].as_array().expect("checks").is_empty());
    assert!(
        fake.calls().is_empty(),
        "cancellation must finish before any VM launch: {:?}",
        fake.calls()
    );
    assert_eq!(
        git_stdout(
            &repository_path,
            &["for-each-ref", "--format=%(refname)", "refs/usine/"]
        ),
        "",
        "the temporary export ref must be removed"
    );
    assert!(!state.join("runs").join("1").exists());
    wait_for_git_subprocess_exit(&fake, Duration::from_secs(5));

    fake.scenario("commit");
    let next = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["next"],
    );
    wait_for_task_status(&state, &next, "checked", Duration::from_secs(10));
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn cancels_during_slow_verifier_export_before_vm_launch() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("delayed_verify_bundle");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["cancelled before verification VM"],
    );
    wait_for_file(
        &fake.data.join("git-bundle-delay-started"),
        Duration::from_secs(10),
    );
    let running = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(running["status"], "running", "{running}");
    assert!(running["candidate_sha"].is_string(), "{running}");

    let id = task["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &id])["status"],
        "cancelled"
    );
    let job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(job["status"], "cancelled", "{job}");
    assert_eq!(job["cleanup_pending"], false, "{job}");
    assert!(job["candidate_sha"].is_string(), "{job}");
    assert!(job["checks"].as_array().expect("checks").is_empty());
    let verifier = job["verifier_vm"].as_str().expect("verifier VM");
    assert!(
        !fake.log_text().contains(&format!("run {verifier}")),
        "cancellation must finish before the verification VM launches"
    );
    let references = git_stdout(
        &repository_path,
        &["for-each-ref", "--format=%(refname)", "refs/usine/"],
    );
    assert!(
        references
            .lines()
            .all(|reference| !reference.contains("/exports/")),
        "{references}"
    );
    assert!(!state.join("runs").join("1").exists());
    wait_for_git_subprocess_exit(&fake, Duration::from_secs(5));

    fake.scenario("commit");
    let next = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["next"],
    );
    wait_for_task_status(&state, &next, "checked", Duration::from_secs(10));
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn graceful_shutdown_stops_a_slow_implementer_export() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("delayed_bundle_export");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["shutdown before VM"],
    );
    wait_for_file(
        &fake.data.join("git-bundle-delay-started"),
        Duration::from_secs(10),
    );

    assert!(daemon.shutdown().success());
    wait_for_git_subprocess_exit(&fake, Duration::from_secs(5));
    assert!(
        fake.calls().is_empty(),
        "shutdown must finish before any VM launch: {:?}",
        fake.calls()
    );
    assert_eq!(
        git_stdout(
            &repository_path,
            &["for-each-ref", "--format=%(refname)", "refs/usine/"]
        ),
        "",
        "the temporary export ref must be removed"
    );
    assert!(!state.join("runs").join("1").exists());

    fake.scenario("commit");
    let daemon = Daemon::start(&state, &fake);
    let task = wait_for_task_status(&state, &task, "checked", Duration::from_secs(10));
    assert_eq!(task["status"], "checked");
    assert_eq!(
        job_get(&state, &json!({ "id": 1 }))["status"],
        "interrupted"
    );
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn interrupts_during_slow_candidate_verification() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("delayed_candidate_verify");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["freeze interrupted"],
    );
    wait_for_file(
        &fake.data.join("git-bundle-delay-started"),
        Duration::from_secs(10),
    );
    let running = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(running["status"], "running", "{running}");
    assert!(running["candidate_sha"].is_null(), "{running}");

    assert!(daemon.shutdown().success());
    wait_for_git_subprocess_exit(&fake, Duration::from_secs(5));
    let implementer = running["implementer_vm"].as_str().expect("implementer VM");
    assert_eq!(
        fake.calls(),
        vec![format!("run {implementer}"), format!("rm {implementer}"),],
        "cancellation must finish before candidate import or verification VM launch"
    );
    assert_eq!(
        git_stdout(
            &repository_path,
            &["for-each-ref", "--format=%(refname)", "refs/usine/"]
        ),
        "",
        "partial candidate refs must be removed"
    );
    assert!(!state.join("runs").join("1").exists());

    fake.scenario("commit");
    let daemon = Daemon::start(&state, &fake);
    let checked = wait_for_task_status(&state, &task, "checked", Duration::from_secs(10));
    assert_eq!(checked["status"], "checked");
    let interrupted = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(interrupted["status"], "interrupted");
    assert!(interrupted["candidate_sha"].is_null(), "{interrupted}");
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    daemon.stop();
}

#[test]
fn preflight_failure_after_interrupted_candidate_does_not_return_the_old_job() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold_verify");
    let state = state_path(&temporary, "state");
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state, &fake);
    let repository = register(&state, &repository_path);
    let repository_id = repository["id"].as_i64().expect("repository id");
    configure(&state, repository_id, "true", 60);
    let task = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["stale result"],
    );
    wait_for_file(
        &fake.data.join("verify-hold-started"),
        Duration::from_secs(10),
    );
    let running = job_get(&state, &json!({ "id": 1 }));
    assert!(running["candidate_sha"].is_string(), "{running}");

    assert!(daemon.shutdown().success());
    fake.scenario("runtime_unavailable");
    let daemon = Daemon::start(&state, &fake);
    let failed = wait_for_task_status(&state, &task, "failed", Duration::from_secs(10));
    assert!(failed["candidate_sha"].is_null(), "{failed}");
    assert!(
        failed["failure"]
            .as_str()
            .expect("failure")
            .contains("microsandbox runtime"),
        "{failed}"
    );
    let interrupted = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(interrupted["status"], "interrupted");
    assert!(interrupted["candidate_sha"].is_string(), "{interrupted}");

    let id = task["id"].as_i64().expect("task id").to_string();
    let stderr = failure(&state, &["task", "run", &id]);
    assert!(
        stderr.contains("is failed"),
        "an earlier interrupted job must not be returned: {stderr}"
    );

    fake.scenario("commit");
    let next = admit(
        &state,
        repository_id,
        &head_sha(&repository_path),
        &["next"],
    );
    wait_for_task_status(&state, &next, "checked", Duration::from_secs(10));
    daemon.stop();
}

#[test]
fn recovery_continues_when_an_unavailable_repository_still_has_pending_cleanup() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    fake.scenario("hold_cleanup_fails");
    let state = state_path(&temporary, "state");
    let owner_path = temporary.path().join("owner");
    let healthy_path = temporary.path().join("healthy");
    init_repository(&owner_path);
    init_repository(&healthy_path);

    let daemon = Daemon::start(&state, &fake);
    let owner_repository = register(&state, &owner_path);
    let owner_repository_id = owner_repository["id"].as_i64().expect("repository id");
    let healthy_repository = register(&state, &healthy_path);
    let healthy_repository_id = healthy_repository["id"].as_i64().expect("repository id");
    configure(&state, owner_repository_id, "true", 60);
    configure(&state, healthy_repository_id, "true", 60);

    let owner_task = admit(
        &state,
        owner_repository_id,
        &head_sha(&owner_path),
        &["owner"],
    );
    wait_for_file(&fake.data.join("hold-started"), Duration::from_secs(10));
    let owner_task_id = owner_task["id"].as_i64().expect("task id").to_string();
    assert_eq!(
        run_json(&state, &["task", "cancel", &owner_task_id])["status"],
        "cancelled"
    );
    assert_eq!(
        job_get(&state, &json!({ "id": 1 }))["cleanup_pending"],
        true
    );

    let healthy_lock_path = healthy_path.join(".git").join("usine-codejob.lock");
    let healthy_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&healthy_lock_path)
        .expect("healthy repository lock");
    FileExt::try_lock_exclusive(&healthy_lock).expect("hold healthy repository lock");
    fake.scenario("commit");
    let healthy_task = admit(
        &state,
        healthy_repository_id,
        &head_sha(&healthy_path),
        &["healthy"],
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(task_get(&state, &healthy_task)["status"], "admitted");
    assert!(failure(&state, &["job", "get", "2"]).contains("does not exist"));

    daemon.stop();
    drop(healthy_lock);
    let moved_owner = temporary.path().join("owner-moved");
    fs::rename(&owner_path, &moved_owner).expect("move unavailable repository");

    let daemon = Daemon::start(&state, &fake);
    let healthy_task =
        wait_for_task_status(&state, &healthy_task, "checked", Duration::from_secs(10));
    assert_eq!(healthy_task["status"], "checked");
    assert_eq!(job_get(&state, &json!({ "id": 2 }))["status"], "succeeded");
    let owner_job = job_get(&state, &json!({ "id": 1 }));
    assert_eq!(owner_job["status"], "cancelled");
    assert_eq!(owner_job["cleanup_pending"], true, "{owner_job}");
    assert!(
        daemon.log_text().contains("cannot recover repository"),
        "the repo-local recovery error must be reported:\n{}",
        daemon.log_text()
    );
    daemon.shutdown();
}

#[test]
fn stalled_campaign_base_fetch_does_not_block_independent_release_or_code_job() {
    let temporary = TempDir::new().expect("temp directory");
    let fake = Fake::new(temporary.path());
    let state = state_path(&temporary, "state");
    let campaign_path = temporary.path().join("campaign");
    let campaign_remote = temporary.path().join("campaign.git");
    let independent_path = temporary.path().join("independent");
    init_repository(&campaign_path);
    init_repository(&independent_path);
    let campaign_base = head_sha(&campaign_path);
    let independent_base = head_sha(&independent_path);
    fs::create_dir_all(&campaign_remote).expect("remote directory");
    git(&campaign_remote, &["init", "-q", "--bare"]);
    let campaign_remote_text = campaign_remote.to_str().expect("UTF-8 remote path");
    git(
        &campaign_path,
        &["push", "-q", campaign_remote_text, "HEAD:refs/heads/main"],
    );
    git(
        &campaign_path,
        &[
            "config",
            &format!("url.{campaign_remote_text}.insteadOf"),
            "https://github.com/acme/widgets.git",
        ],
    );

    let daemon = Daemon::start(&state, &fake);
    let campaign_repository = register(&state, &campaign_path);
    let campaign_repository_id = campaign_repository["id"]
        .as_i64()
        .expect("campaign repository id");
    let independent_repository = register(&state, &independent_path);
    let independent_repository_id = independent_repository["id"]
        .as_i64()
        .expect("independent repository id");
    configure(&state, independent_repository_id, "true", 60);
    configure_delivery(&state, campaign_repository_id, "acme", "widgets", "main");
    let proposals = write_proposals(
        temporary.path(),
        "stalled.json",
        json!([
            {
                "key": "blocked_root",
                "repository_id": campaign_repository_id,
                "base_sha": campaign_base,
                "merge": true,
            },
            {
                "key": "blocked_child",
                "repository_id": campaign_repository_id,
                "base_sha": campaign_base,
                "depends_on": ["blocked_root"],
            },
            {
                "key": "independent",
                "repository_id": independent_repository_id,
                "base_sha": independent_base,
                "depends_on": ["blocked_root"],
            },
        ]),
    );
    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &campaign_repository_id.to_string(),
            "--anchor",
            &campaign_base,
            "--goal",
            "prove stalled fetch isolation",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id = campaign["id"].as_i64().expect("campaign id");
    let root = wait_for_campaign_proposal(
        &state,
        campaign_id,
        "blocked_root",
        |proposal| proposal["task_id"].is_number(),
        Duration::from_secs(10),
    );
    let root_task = root["task_id"].as_i64().expect("root task id");
    assert!(daemon.shutdown().success());

    git(&campaign_path, &["checkout", "-q", "-b", "unverified"]);
    fs::write(
        campaign_path.join("unverified.txt"),
        "not merged on the authorized branch\n",
    )
    .expect("unverified file");
    git(&campaign_path, &["add", "."]);
    git(
        &campaign_path,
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
    let unverified = head_sha(&campaign_path);
    {
        let mut connection = store::open(&state).expect("database");
        let job = store::start_code_job(
            &mut connection,
            campaign_repository_id,
            root_task,
            &campaign_base,
            "test",
        )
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

    fake.scenario("stalled_campaign_fetch");
    let daemon = Daemon::start(&state, &fake);
    wait_for_file(
        &fake.data.join("campaign-fetch-started"),
        Duration::from_secs(10),
    );
    let independent = wait_for_campaign_proposal(
        &state,
        campaign_id,
        "independent",
        |proposal| proposal["task_id"].is_number(),
        Duration::from_secs(10),
    );
    let independent_task = independent["task_id"]
        .as_i64()
        .expect("independent task id");
    let task = wait_for_task_status(
        &state,
        &json!({ "id": independent_task }),
        "checked",
        Duration::from_secs(10),
    );
    assert_eq!(task["base_sha"], independent_base);
    let campaign = campaign_get(&state, campaign_id);
    let blocked_child = campaign["proposals"]
        .as_array()
        .and_then(|proposals| {
            proposals
                .iter()
                .find(|proposal| proposal["key"] == "blocked_child")
        })
        .expect("blocked child");
    assert!(
        blocked_child["task_id"].is_null(),
        "the stalled branch must not admit its dependent"
    );
    assert!(
        !fake.data.join("campaign-fetch-release").exists(),
        "the campaign fetch must still be stalled when independent work completes"
    );
    assert!(daemon.shutdown().success());
}
