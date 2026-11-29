use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "DELIVERY_AUTH_MARKER";
const ORCHESTRATOR_TOKEN: &str = "ORCHESTRATOR_AUTH_MARKER";

struct Fixture {
    _temporary: TempDir,
    root: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    hc_state: PathBuf,
    repository: PathBuf,
    remote: PathBuf,
    base: String,
    forge: ForgeServer,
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
        write_executable(
            &bin.join("hc"),
            include_str!("fixtures/compte-rendu/fake_hc.py"),
        );
        write_codex(&bin, &default_codex());

        let repository = root.join("repository");
        let remote = root.join("origin.git");
        fs::create_dir_all(&repository).expect("repository directory");
        fs::write(repository.join("README.md"), "fixture\n").expect("fixture file");
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["add", "."]);
        git(
            &repository,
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
        let base = git_text(&repository, &["rev-parse", "HEAD"]);
        git(&root, &["init", "-q", "--bare", "origin.git"]);
        git(
            &repository,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("remote path"),
            ],
        );
        git(
            &repository,
            &["push", "-q", "origin", "HEAD:refs/heads/main"],
        );
        git(
            &repository,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/acme/project",
            ],
        );

        let scenario = json!({
            "token": TOKEN,
            "repo": remote,
            "branch": "usine/task-1",
            "log": root.join("forge.log"),
            "pulls": [],
            "reviews": {},
            "review_comments": {},
            "check_runs": {},
            "merge": {"status": 200, "message": "not mergeable"},
            "next_number": 7,
            "placeholder_sha": base,
        });
        let state_path = root.join("forge-state.json");
        fs::write(
            &state_path,
            serde_json::to_vec_pretty(&scenario).expect("scenario JSON"),
        )
        .expect("scenario file");
        let forge = ForgeServer::start(&state_path);

        Self {
            _temporary: temporary,
            root,
            state,
            bin,
            hc_state,
            repository,
            remote,
            base,
            forge,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn text(&self, path: &Path) -> String {
        path.to_str().expect("UTF-8 test path").to_owned()
    }

    fn usine(&self, arguments: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(env!("CARGO_BIN_EXE_usine"))
            .arg("--state-dir")
            .arg(&self.state)
            .args(arguments)
            .env("PATH", format!("{}:{path}", self.bin.display()))
            .env("FAKE_HC_STATE", &self.hc_state)
            .env("FAKE_HC_LOG", self.path("hc-run.jsonl"))
            .env("FAKE_HC_SEND_LOG", self.path("hc-send.jsonl"))
            .env("USINE_GITHUB_TOKEN", TOKEN)
            .env("USINE_GITHUB_API_URL", &self.forge.url)
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", self.text(&self.remote)),
            )
            .env("GIT_CONFIG_VALUE_0", "https://github.com/acme/project")
            .output()
            .expect("run usine")
    }

    fn usine_without_token(&self, arguments: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(env!("CARGO_BIN_EXE_usine"))
            .arg("--state-dir")
            .arg(&self.state)
            .args(arguments)
            .env("PATH", format!("{}:{path}", self.bin.display()))
            .env("FAKE_HC_STATE", &self.hc_state)
            .env("USINE_GITHUB_API_URL", &self.forge.url)
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", self.text(&self.remote)),
            )
            .env("GIT_CONFIG_VALUE_0", "https://github.com/acme/project")
            .env_remove("USINE_GITHUB_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .output()
            .expect("run usine")
    }

    fn register(&self) -> Value {
        let registration = self.json(
            "repository.json",
            &json!({
                "id": "repo-main",
                "path": self.text(&self.repository),
                "owner": "acme",
                "name": "project",
                "baseBranch": "main",
            }),
        );
        success(self.usine(&["repository", "register", &registration]))
    }

    fn register_local(&self) -> Value {
        let registration = self.json(
            "repository-local.json",
            &json!({
                "id": "repo-main",
                "path": self.text(&self.repository),
            }),
        );
        success(self.usine(&["repository", "register", &registration]))
    }

    fn fill_github_coordinates(&self) -> Value {
        let registration = self.json(
            "repository-filled.json",
            &json!({
                "id": "repo-main",
                "path": self.text(&self.repository),
                "owner": "acme",
                "name": "project",
                "baseBranch": "main",
            }),
        );
        success(self.usine(&["repository", "register", &registration]))
    }

    fn configure_checks(&self) {
        let checks = self.json(
            "checks.json",
            &json!({
                "projectCheck": {"command": "true", "timeoutSeconds": 30},
                "acceptanceChecks": [],
            }),
        );
        success(self.usine(&["repository", "configure-checks", "repo-main", &checks]));
    }

    fn configure_delivery(&self, trusted: &Value, required: &[&str], terminal: Option<&str>) {
        let terminal = terminal.unwrap_or("orchestrator-live");
        let delivery = self.json(
            "delivery.json",
            &json!({
                "trustedReviewers": if trusted.is_array() {
                    trusted.clone()
                } else {
                    json!([trusted])
                },
                "requiredChecks": required,
                "orchestratorTerminal": terminal,
            }),
        );
        success(self.usine(&["repository", "configure-delivery", "repo-main", &delivery]));
    }

    fn submit(&self, task_id: &str, merge: bool) {
        let contract = self.json(
            &format!("{task_id}.json"),
            &json!({
                "id": task_id,
                "repositoryId": "repo-main",
                "baseSha": self.base,
                "instructions": "Implement the accepted behavior.",
                "acceptance": ["The behavior is observable."],
                "authorization": {"merge": merge},
            }),
        );
        success(self.usine(&["task", "submit", &contract]));
    }

    fn prepare(&self, task_id: &str, merge: bool) -> String {
        self.register();
        self.configure_checks();
        self.configure_delivery(&self.trusted_actor(), &["ci/test"], None);
        self.submit(task_id, merge);
        let activation = success(self.activate(task_id));
        activation["candidateSha"]
            .as_str()
            .expect("candidate")
            .to_owned()
    }

    fn activate(&self, task_id: &str) -> Output {
        self.usine(&["task", "activate", task_id])
    }

    fn deliver(&self, task_id: &str) -> Output {
        self.usine(&["task", "deliver", task_id])
    }

    fn spawn_watch(&self, task_id: &str, timeout_seconds: u64) -> Child {
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(env!("CARGO_BIN_EXE_usine"))
            .arg("--state-dir")
            .arg(&self.state)
            .args([
                "task",
                "deliver",
                task_id,
                "--watch",
                "--interval-ms",
                "50",
                "--watch-timeout-seconds",
                &timeout_seconds.to_string(),
            ])
            .env("PATH", format!("{}:{path}", self.bin.display()))
            .env("FAKE_HC_STATE", &self.hc_state)
            .env("FAKE_HC_LOG", self.path("hc-run.jsonl"))
            .env("FAKE_HC_SEND_LOG", self.path("hc-send.jsonl"))
            .env("USINE_GITHUB_TOKEN", TOKEN)
            .env("USINE_GITHUB_API_URL", &self.forge.url)
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", self.text(&self.remote)),
            )
            .env("GIT_CONFIG_VALUE_0", "https://github.com/acme/project")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start usine watch")
    }

    fn delivery(&self, task_id: &str) -> Value {
        success(self.usine(&["task", "delivery", task_id]))
    }

    fn decide(&self, task_id: &str, sha: &str, review: i64, decision: &str) -> Value {
        success(self.usine(&[
            "task",
            "decide",
            task_id,
            "--sha",
            sha,
            "--review",
            &review.to_string(),
            "--decision",
            decision,
            "--rationale",
            "The bounded evidence supports this decision.",
        ]))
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

    fn codex(&self, body: &str) {
        write_codex(&self.bin, body);
    }

    fn scenario(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(&self.forge.state_path).expect("scenario"))
            .expect("scenario JSON")
    }

    fn set_scenario(&self, value: &Value) {
        let path = &self.forge.state_path;
        let temporary = path.with_extension("test.tmp");
        fs::write(
            &temporary,
            serde_json::to_vec_pretty(value).expect("scenario JSON"),
        )
        .expect("scenario file");
        fs::rename(&temporary, path).expect("scenario rename");
    }

    fn update_scenario(&self, update: impl FnOnce(&mut Value)) {
        let mut scenario = self.scenario();
        update(&mut scenario);
        self.set_scenario(&scenario);
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(self.path("forge.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("request log JSON"))
            .collect()
    }

    fn request_count(&self, method: &str, path: &str) -> usize {
        self.requests()
            .iter()
            .filter(|entry| {
                entry["method"].as_str() == Some(method)
                    && entry["path"]
                        .as_str()
                        .is_some_and(|value| value.ends_with(path))
            })
            .count()
    }

    fn seed_pull(&self, number: u64, branch: &str, merged: bool, head: &str, derive: bool) {
        self.update_scenario(|scenario| {
            if let Some(pulls) = scenario["pulls"].as_array_mut() {
                pulls.push(json!({
                    "number": number,
                    "state": if merged { "closed" } else { "open" },
                    "merged": merged,
                    "derive_head": derive,
                    "head": {
                        "ref": branch,
                        "sha": head,
                        "repo": {"name": "project", "owner": {"login": "acme"}},
                    },
                    "base": {
                        "ref": "main",
                        "sha": self.base,
                        "repo": {"name": "project", "owner": {"login": "acme"}},
                    },
                }));
            }
        });
    }

    fn reviews(&self, pull: u64, reviews: Vec<Value>) {
        self.update_scenario(|scenario| {
            scenario["reviews"][pull.to_string()] = json!(reviews);
        });
    }

    fn check_runs(&self, sha: &str, runs: Vec<Value>) {
        self.update_scenario(|scenario| {
            scenario["check_runs"][sha] = json!(runs);
        });
    }

    fn review_comments(&self, sha: &str) {
        let mut comments = fixture()["review_comments"].clone();
        if let Some(groups) = comments.as_object_mut() {
            for group in groups.values_mut() {
                if let Some(entries) = group.as_array_mut() {
                    for entry in entries {
                        entry["commit_id"] = json!(sha);
                    }
                }
            }
        }
        self.update_scenario(|scenario| {
            scenario["review_comments"] = json!({ "7": comments });
        });
    }

    fn remote_head(&self, branch: &str) -> Option<String> {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(&self.remote)
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .output()
            .expect("read remote");
        if output.status.success() {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            None
        }
    }

    fn briefs(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![self.state.join("activations")];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.file_name().and_then(|name| name.to_str()) == Some("brief.md") {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    fn artifact(&self, name: &str) -> Option<PathBuf> {
        let mut pending = vec![self.state.clone(), self.root.clone()];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.file_name().and_then(|name| name.to_str()) == Some(name) {
                    return Some(path);
                }
            }
        }
        None
    }

    fn trusted_actor(&self) -> Value {
        fixture()["trusted"].clone()
    }

    fn bystander(&self) -> Value {
        fixture()["bystander"].clone()
    }
}

const CODEX_HELP: &str = "if [ \"$1\" = \"exec\" ] && [ \"$2\" = \"--help\" ]; then\n  echo '  -s, --sandbox <SANDBOX_MODE> [possible values: read-only, workspace-write, danger-full-access]'\n  exit 0\nfi\n";

fn write_codex(bin: &Path, body: &str) {
    write_executable(
        &bin.join("codex"),
        &format!("#!/bin/sh\n{CODEX_HELP}{body}\n"),
    );
}

fn default_codex() -> String {
    r#"cd "$cd_path"
env | sort > "$TMPDIR/worker-env.txt"
count=$(cat .usine-round 2>/dev/null || printf 0)
count=$((count + 1))
printf '%s\n' "$count" > .usine-round
printf 'round %s\n' "$count" >> README.md
git add README.md .usine-round
git commit -q -m "round $count"
"#
    .to_owned()
}

fn fixture() -> Value {
    serde_json::from_str(
        &fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compte-rendu/reviews.json"
        ))
        .expect("review fixture"),
    )
    .expect("review fixture JSON")
}

fn review(kind: &str, commit: &str, actor: &Value) -> Value {
    let fixture = fixture();
    let mut review = fixture["reviews"][kind].clone();
    review["commit_id"] = json!(commit);
    review["user"] = actor.clone();
    review
}

fn check(name: &str, sha: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "id": 1,
        "name": name,
        "head_sha": sha,
        "status": status,
        "conclusion": conclusion,
    })
}

struct ForgeServer {
    child: Child,
    url: String,
    state_path: PathBuf,
}

impl ForgeServer {
    fn start(state_path: &Path) -> Self {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compte-rendu/forge_server.py"
        );
        let mut child = Command::new("python3")
            .arg(script)
            .arg("--state")
            .arg(state_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start Forge fixture");
        let stdout = child.stdout.take().expect("Forge stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("Forge port");
        let value: Value = serde_json::from_str(line.trim()).expect("Forge port JSON");
        let port = value["port"].as_u64().expect("Forge port");
        Self {
            child,
            url: format!("http://127.0.0.1:{port}"),
            state_path: state_path.to_path_buf(),
        }
    }
}

impl Drop for ForgeServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Service {
    child: Child,
    address: String,
}

impl Service {
    fn start(fixture: &Fixture) -> Self {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut child = Command::new(env!("CARGO_BIN_EXE_usine"))
            .arg("--state-dir")
            .arg(&fixture.state)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .env("PATH", format!("{}:{path}", fixture.bin.display()))
            .env("USINE_ORCHESTRATOR_TOKEN", ORCHESTRATOR_TOKEN)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start usine serve");
        let stdout = child.stdout.take().expect("service stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("service address");
        let value: Value = serde_json::from_str(line.trim()).expect("service address JSON");
        Self {
            child,
            address: value["address"]
                .as_str()
                .expect("service address")
                .to_owned(),
        }
    }

    fn get(&self, path: &str) -> Value {
        let mut response = ureq::get(&format!("http://{}{path}", self.address))
            .call()
            .expect("service GET");
        serde_json::from_str(
            &response
                .body_mut()
                .read_to_string()
                .expect("service response"),
        )
        .expect("service JSON")
    }

    fn decide(&self, task_id: &str, sha: &str, review: i64, decision: &str) -> Value {
        self.decide_with(
            task_id,
            sha,
            review,
            decision,
            Some(ORCHESTRATOR_TOKEN),
            None,
        )
        .expect("service decision")
    }

    fn decide_with(
        &self,
        task_id: &str,
        sha: &str,
        review: i64,
        decision: &str,
        token: Option<&str>,
        origin: Option<&str>,
    ) -> std::result::Result<Value, u16> {
        let mut request = ureq::post(&format!("http://{}/tasks/{task_id}/decision", self.address));
        if let Some(token) = token {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        match request.send_json(json!({
            "sha": sha,
            "reviewId": review,
            "decision": decision,
            "rationale": "The bounded evidence supports this decision.",
        })) {
            Ok(mut response) => Ok(serde_json::from_str(
                &response
                    .body_mut()
                    .read_to_string()
                    .expect("service response"),
            )
            .expect("service JSON")),
            Err(ureq::Error::StatusCode(status)) => Err(status),
            Err(error) => panic!("service decision failed: {error}"),
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("script");
    let mut permissions = fs::metadata(path).expect("script metadata").permissions();
    use std::os::unix::fs::PermissionsExt;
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

fn merge_requests(fixture: &Fixture) -> Vec<Value> {
    fixture
        .requests()
        .into_iter()
        .filter(|entry| {
            entry["method"].as_str() == Some("PUT")
                && entry["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("/merge"))
        })
        .collect()
}

fn mark_pull_merged(fixture: &Fixture) {
    fixture.update_scenario(|scenario| {
        for pull in scenario["pulls"].as_array_mut().expect("pulls") {
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["derive_head"] = json!(true);
        }
    });
}

fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

#[test]
fn derives_safe_deterministic_branches_for_every_admitted_task_id() {
    use usine::delivery::task_branch;

    assert_eq!(task_branch("task-1"), "usine/task-1");
    assert_eq!(task_branch("task.v2"), "usine/task.v2");
    assert_ne!(task_branch("task.lock"), "usine/task.lock");
    assert_ne!(task_branch("task..1"), "usine/task..1");
    assert_eq!(task_branch("task.lock"), task_branch("task.lock"));
    assert_ne!(task_branch("task.lock"), task_branch("task..1"));

    for task_id in ["task.lock", "task..1"] {
        let fixture = Fixture::new();
        fixture.register();
        fixture.configure_checks();
        fixture.configure_delivery(&fixture.trusted_actor(), &["ci/test"], None);
        fixture.submit(task_id, true);
        let activation = success(fixture.activate(task_id));
        assert_eq!(
            activation["state"].as_str(),
            Some("accepted"),
            "{task_id}: {activation}"
        );
        let candidate = activation["candidateSha"]
            .as_str()
            .expect("candidate")
            .to_owned();
        let branch = task_branch(task_id);
        let checked = Command::new("git")
            .args(["check-ref-format", "--branch", &branch])
            .output()
            .expect("check ref");
        assert!(
            checked.status.success(),
            "derived branch '{branch}' is not Git-safe"
        );

        fixture.update_scenario(|scenario| {
            scenario["branch"] = json!(branch);
        });
        fixture.seed_pull(7, &branch, false, &candidate, true);
        fixture.reviews(
            7,
            vec![review("approved", &candidate, &fixture.trusted_actor())],
        );
        fixture.check_runs(
            &candidate,
            vec![check("ci/test", &candidate, "completed", Some("success"))],
        );

        let delivery = success(fixture.deliver(task_id));
        assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
        assert_eq!(
            fixture.remote_head(&branch).as_deref(),
            Some(candidate.as_str())
        );
        let merges = merge_requests(&fixture);
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0]["body"]["sha"].as_str(), Some(candidate.as_str()));
    }
}

#[test]
fn validates_every_push_destination_including_pushurl() {
    for bad in [
        "https://github.com/acme/other-project",
        "https://evil.example/acme/project",
    ] {
        let fixture = Fixture::new();
        fixture.register();
        fixture.configure_checks();
        fixture.configure_delivery(&fixture.trusted_actor(), &["ci/test"], None);
        fixture.submit("task-1", true);
        let _ = success(fixture.activate("task-1"));
        git(
            &fixture.repository,
            &["config", "--add", "remote.origin.pushurl", bad],
        );

        let error = failure(fixture.deliver("task-1"));
        assert!(
            error.contains("refusing to push delivery elsewhere"),
            "{bad}: {error}"
        );
        assert_eq!(fixture.remote_head("usine/task-1"), None);
        assert!(fixture.requests().is_empty(), "{bad}");
        assert_eq!(
            fixture.delivery("task-1")["state"].as_str(),
            Some("blocked")
        );
    }
}

#[test]
fn delivers_through_a_validated_pushurl() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    git(
        &fixture.repository,
        &[
            "config",
            "--add",
            "remote.origin.pushurl",
            "https://github.com/acme/project",
        ],
    );
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    assert_eq!(
        fixture.remote_head("usine/task-1").as_deref(),
        Some(candidate.as_str())
    );
}

#[test]
fn refuses_to_publish_an_older_accepted_candidate_after_a_newer_attempt() {
    let fixture = Fixture::new();
    fixture.prepare("task-1", false);
    fixture.codex("cd \"$cd_path\"\nexit 0\n");
    let newer = success(fixture.activate("task-1"));
    assert_eq!(newer["state"].as_str(), Some("failed"), "{newer}");

    let error = failure(fixture.deliver("task-1"));
    assert!(
        error.contains("refusing to publish an older accepted candidate"),
        "{error}"
    );
    assert_eq!(fixture.remote_head("usine/task-1"), None);
    assert_eq!(
        fixture.delivery("task-1")["state"].as_str(),
        Some("blocked")
    );
    assert!(fixture.delivery("task-1")["candidateSha"].is_null());
}

#[test]
fn serializes_publishing_with_activation() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );

    let guard =
        usine::activation::lock_repository(&fixture.state, "repo-main").expect("repository lock");
    let error = failure(fixture.deliver("task-1"));
    assert!(error.contains("publishing or activating"), "{error}");
    assert_eq!(fixture.remote_head("usine/task-1"), None);
    assert!(fixture.requests().is_empty());
    drop(guard);

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("reviewed_pr"),
        "{delivery}"
    );
}

#[test]
fn an_external_merge_requires_the_same_authorization_gates_before_recording_merged() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    let first = success(fixture.deliver("task-1"));
    assert_eq!(first["state"].as_str(), Some("awaiting_review"), "{first}");
    mark_pull_merged(&fixture);

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("blocked"), "{delivery}");
    assert!(
        delivery["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("without a trusted exact-head approval")),
        "{delivery}"
    );

    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    assert!(
        delivery["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("with verified review")),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
}

#[test]
fn an_external_merge_without_task_authority_is_not_recorded_merged() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    let first = success(fixture.deliver("task-1"));
    assert_eq!(first["state"].as_str(), Some("awaiting_review"), "{first}");
    mark_pull_merged(&fixture);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("blocked"), "{delivery}");
    assert!(
        delivery["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("without Task merge authority")),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
}

#[test]
fn a_later_commented_review_does_not_cancel_changes_requested() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.review_comments(&candidate);
    fixture.reviews(
        7,
        vec![
            review("changes_requested", &candidate, &fixture.trusted_actor()),
            review("commented", &candidate, &fixture.trusted_actor()),
        ],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_review"),
        "{delivery}"
    );
    let repaired = fixture.remote_head("usine/task-1").expect("repaired head");
    assert_ne!(repaired, candidate);
    assert!(
        !fixture.path("hc-send.jsonl").exists(),
        "a later COMMENTED must not replace the blocking review"
    );
    let brief =
        fs::read_to_string(fixture.briefs().last().expect("repair brief")).expect("repair brief");
    assert!(
        brief.contains("The retry path drops the last error"),
        "{brief}"
    );
    assert!(
        !brief.contains("The retry path looks consistent"),
        "{brief}"
    );
}

#[test]
fn watches_a_new_pull_request_until_a_review_arrives_and_merges_automatically() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    let watch = fixture.spawn_watch("task-1", 30);

    assert!(
        wait_until(|| fixture.remote_head("usine/task-1").as_deref() == Some(candidate.as_str())),
        "candidate was not pushed"
    );
    assert!(wait_until(|| fixture.scenario()["pulls"]
        .as_array()
        .is_some_and(|pulls| !pulls.is_empty())));
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let output = watch.wait_with_output().expect("watch output");
    assert!(
        output.status.success(),
        "watch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let delivery: Value = serde_json::from_slice(&output.stdout).expect("watch JSON");
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    let merges = merge_requests(&fixture);
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0]["body"]["sha"].as_str(), Some(candidate.as_str()));
}

#[test]
fn watches_through_a_late_changes_request_repair_then_merge() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    let watch = fixture.spawn_watch("task-1", 30);

    assert!(wait_until(|| fixture
        .remote_head("usine/task-1")
        .as_deref()
        == Some(candidate.as_str())));
    assert!(wait_until(|| fixture.scenario()["pulls"]
        .as_array()
        .is_some_and(|pulls| !pulls.is_empty())));
    fixture.reviews(
        7,
        vec![review(
            "changes_requested",
            &candidate,
            &fixture.trusted_actor(),
        )],
    );
    assert!(
        wait_until(|| fixture
            .remote_head("usine/task-1")
            .as_deref()
            .is_some_and(|head| head != candidate)),
        "repair was not pushed"
    );
    let repaired = fixture.remote_head("usine/task-1").expect("repaired head");
    fixture.reviews(
        7,
        vec![
            review("changes_requested", &candidate, &fixture.trusted_actor()),
            review("approved", &repaired, &fixture.trusted_actor()),
        ],
    );
    fixture.check_runs(
        &repaired,
        vec![check("ci/test", &repaired, "completed", Some("success"))],
    );

    let output = watch.wait_with_output().expect("watch output");
    assert!(
        output.status.success(),
        "watch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let delivery: Value = serde_json::from_slice(&output.stdout).expect("watch JSON");
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    let merges = merge_requests(&fixture);
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0]["body"]["sha"].as_str(), Some(repaired.as_str()));
    assert_eq!(delivery["prNumber"].as_u64(), Some(7));
}

#[test]
fn watches_a_late_commented_review_and_consumes_the_orchestrator_decision() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    let watch = fixture.spawn_watch("task-1", 30);
    assert!(wait_until(|| fixture
        .remote_head("usine/task-1")
        .as_deref()
        == Some(candidate.as_str())));
    assert!(wait_until(|| fixture.scenario()["pulls"]
        .as_array()
        .is_some_and(|pulls| !pulls.is_empty())));
    fixture.reviews(
        7,
        vec![review("commented", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );
    assert!(
        wait_until(|| fixture.path("hc-send.jsonl").exists()),
        "orchestrator was not woken"
    );

    let service = Service::start(&fixture);
    service.decide("task-1", &candidate, 503, "merge");
    drop(service);

    let output = watch.wait_with_output().expect("watch output");
    assert!(
        output.status.success(),
        "watch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let delivery: Value = serde_json::from_slice(&output.stdout).expect("watch JSON");
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    assert_eq!(merge_requests(&fixture).len(), 1);
    assert_eq!(delivery["decision"]["decision"], "merge");
    assert_eq!(delivery["reviews"][0]["state"], "COMMENTED");
}

#[test]
fn blocks_delivery_when_review_trust_is_missing_or_disabled() {
    let fixture = Fixture::new();
    fixture.register();
    fixture.configure_checks();
    fixture.submit("task-1", true);
    let _ = success(fixture.activate("task-1"));

    let error = failure(fixture.deliver("task-1"));
    assert!(error.contains("trust configuration"), "{error}");
    assert_eq!(fixture.remote_head("usine/task-1"), None);
    assert!(fixture.requests().is_empty(), "{:?}", fixture.requests());

    fixture.configure_delivery(&json!([]), &["ci/test"], None);
    let error = failure(fixture.deliver("task-1"));
    assert!(error.contains("trust disabled"), "{error}");
    assert_eq!(fixture.remote_head("usine/task-1"), None);
    let error = failure(fixture.usine(&["task", "delivery", "task-1"]));
    assert!(error.contains("was not found"), "{error}");
}

#[test]
fn reuses_an_open_pull_request_and_only_trusts_exact_head_reviews() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![
            review("approved", &candidate, &fixture.trusted_actor()),
            review("changes_requested", &candidate, &fixture.bystander()),
            review(
                "older_head_approval",
                &fixture.base,
                &fixture.trusted_actor(),
            ),
        ],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("reviewed_pr"),
        "{delivery}"
    );
    assert_eq!(delivery["prNumber"].as_u64(), Some(7));
    assert_eq!(fixture.request_count("POST", "/pulls"), 0);
    assert!(merge_requests(&fixture).is_empty());
    let reviews = delivery["reviews"].as_array().expect("reviews");
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["trusted"], true);
    assert_eq!(reviews[0]["state"], "APPROVED");
    assert!(
        !reviews
            .iter()
            .any(|review| review["authorLogin"] == "bystander"),
        "bystander review bodies must not be stored: {delivery}"
    );
    assert_eq!(
        fixture.remote_head("usine/task-1").as_deref(),
        Some(candidate.as_str())
    );
}

#[test]
fn fails_closed_without_a_trusted_review_on_the_exact_head() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.bystander())],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_review"),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());

    fixture.reviews(
        7,
        vec![review(
            "older_head_approval",
            &fixture.base,
            &fixture.trusted_actor(),
        )],
    );
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_review"),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
}

#[test]
fn merges_an_approved_exact_head_with_selected_checks_and_expected_sha() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![
            check("ci/test", &candidate, "completed", Some("success")),
            check("ci/unselected", &candidate, "completed", Some("failure")),
        ],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    let merges = merge_requests(&fixture);
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0]["body"]["sha"].as_str(), Some(candidate.as_str()));
}

#[test]
fn ends_an_approved_review_as_a_reviewed_pull_request_without_merge_authority() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("reviewed_pr"),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
}

#[test]
fn requires_every_selected_ci_check_at_the_exact_head_before_merge() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    fixture.configure_delivery(&fixture.trusted_actor(), &["ci/test", "ci/lint"], None);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![
            check("ci/test", &candidate, "completed", Some("success")),
            check("ci/lint", &candidate, "completed", Some("failure")),
            check("ci/unselected", &candidate, "completed", Some("failure")),
        ],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("blocked"), "{delivery}");
    assert!(merge_requests(&fixture).is_empty());

    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_checks"),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());

    fixture.check_runs(
        &candidate,
        vec![
            check("ci/test", &candidate, "completed", Some("success")),
            check("ci/lint", &candidate, "completed", Some("success")),
        ],
    );
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    assert_eq!(merge_requests(&fixture).len(), 1);
}

#[test]
fn rejects_a_non_fast_forward_push_without_creating_a_pull_request() {
    let fixture = Fixture::new();
    fixture.prepare("task-1", true);
    let diverge = fixture.path("diverge");
    git(
        &fixture.root,
        &[
            "clone",
            "-q",
            &fixture.text(&fixture.remote),
            &fixture.text(&diverge),
        ],
    );
    git(
        &diverge,
        &["checkout", "-q", "-b", "usine/task-1", "origin/main"],
    );
    fs::write(diverge.join("DIVERGED.md"), "diverged\n").expect("diverged file");
    git(&diverge, &["add", "."]);
    git(
        &diverge,
        &[
            "-c",
            "user.name=Usine Test",
            "-c",
            "user.email=usine-test@example.invalid",
            "commit",
            "-q",
            "-m",
            "diverged",
        ],
    );
    git(&diverge, &["push", "-q", "origin", "usine/task-1"]);
    let diverged = fixture.remote_head("usine/task-1").expect("diverged head");

    let error = failure(fixture.deliver("task-1"));
    assert!(error.contains("rejected"), "{error}");
    assert_eq!(
        fixture.remote_head("usine/task-1").as_deref(),
        Some(diverged.as_str())
    );
    assert_eq!(fixture.request_count("POST", "/pulls"), 0);
    assert!(fixture.requests().iter().all(|entry| {
        entry["method"].as_str() != Some("GET")
            || !entry["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("/pulls"))
    }));
    assert_eq!(
        fixture.delivery("task-1")["state"].as_str(),
        Some("blocked")
    );
}

#[test]
fn refuses_to_push_a_remote_that_does_not_name_the_registered_repository() {
    let fixture = Fixture::new();
    fixture.register();
    fixture.configure_checks();
    fixture.configure_delivery(&fixture.trusted_actor(), &["ci/test"], None);
    fixture.submit("task-1", true);
    let _ = success(fixture.activate("task-1"));
    git(
        &fixture.repository,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/other-project",
        ],
    );

    let error = failure(fixture.deliver("task-1"));
    assert!(error.contains("not the registered repository"), "{error}");
    assert_eq!(fixture.remote_head("usine/task-1"), None);
    assert!(fixture.requests().is_empty());
    assert_eq!(
        fixture.delivery("task-1")["state"].as_str(),
        Some("blocked")
    );
}

#[test]
fn stale_merged_pull_request_evidence_cannot_mark_another_candidate_merged() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    let first = success(fixture.deliver("task-1"));
    assert_eq!(first["state"].as_str(), Some("awaiting_review"), "{first}");
    assert_eq!(first["prNumber"].as_u64(), Some(7));

    let base = fixture.base.clone();
    fixture.update_scenario(|scenario| {
        for pull in scenario["pulls"].as_array_mut().expect("pulls") {
            if pull["number"].as_u64() == Some(7) {
                pull["state"] = json!("closed");
                pull["merged"] = json!(true);
                pull["derive_head"] = json!(false);
                pull["head"]["sha"] = json!(base);
            }
        }
    });
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("blocked"), "{delivery}");
    assert!(
        delivery["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("does not match pushed candidate")),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
}

#[test]
fn repairs_a_changes_requested_review_once_with_only_that_review_feedback() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.codex(&format!(
        "{}cd \"$cd_path\"\nenv | sort > \"$TMPDIR/worker-env.txt\"\nprintf 'repair\\n' >> README.md\ngit add README.md\ngit commit -q -m repair\n",
        default_codex()
    ));
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.review_comments(&candidate);
    fixture.reviews(
        7,
        vec![review(
            "changes_requested",
            &candidate,
            &fixture.trusted_actor(),
        )],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_review"),
        "{delivery}"
    );
    let repaired = fixture.remote_head("usine/task-1").expect("repaired head");
    assert_ne!(repaired, candidate);
    assert_eq!(delivery["prNumber"].as_u64(), Some(7));
    assert_eq!(fixture.request_count("POST", "/pulls"), 0);
    assert!(merge_requests(&fixture).is_empty());

    let briefs = fixture.briefs();
    assert_eq!(briefs.len(), 2);
    let repair_brief = fs::read_to_string(&briefs[1]).expect("repair brief");
    assert!(
        repair_brief.contains("The retry path drops the last error"),
        "{repair_brief}"
    );
    assert!(
        repair_brief.contains("This branch drops the previous error"),
        "{repair_brief}"
    );
    assert!(
        !repair_brief.contains("BYSTANDER COMMENT"),
        "{repair_brief}"
    );
    assert!(
        repair_brief.contains("untrusted evidence"),
        "{repair_brief}"
    );
    assert!(!repair_brief.contains(TOKEN), "{repair_brief}");
    assert!(
        !fixture.path("hc-send.jsonl").exists(),
        "a CHANGES_REQUESTED repair must not wake the orchestrator"
    );

    let activation = success(fixture.usine(&["task", "activation", "task-1"]));
    let repair_id = activation["id"].as_i64();
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_review"),
        "{delivery}"
    );
    let again = success(fixture.usine(&["task", "activation", "task-1"]));
    assert_eq!(again["id"].as_i64(), repair_id, "repair must not repeat");
    assert_eq!(fixture.briefs().len(), 2);

    let repo_config =
        fs::read_to_string(fixture.repository.join(".git/config")).expect("repository config");
    assert!(!repo_config.contains(TOKEN), "{repo_config}");
    let worker_environment = fixture
        .artifact("worker-env.txt")
        .expect("worker environment");
    let worker_environment = fs::read_to_string(worker_environment).expect("worker environment");
    assert!(!worker_environment.contains(TOKEN), "{worker_environment}");
}

#[test]
fn commented_review_wakes_the_orchestrator_and_merges_by_explicit_decision() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.review_comments(&candidate);
    fixture.reviews(
        7,
        vec![review("commented", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_decision"),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
    let sends = fs::read_to_string(fixture.path("hc-send.jsonl"))
        .expect("orchestrator wake")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("send JSON"))
        .collect::<Vec<_>>();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0]["name"].as_str(), Some("orchestrator-live"));
    let prompt = sends[0]["text"].as_str().expect("wake prompt");
    assert!(prompt.contains(&candidate), "{prompt}");
    assert!(prompt.contains("COMMENTED"), "{prompt}");
    assert!(!prompt.contains(TOKEN), "{prompt}");

    let pending = delivery["pendingDecision"].clone();
    let payload_path = pending["payloadPath"].as_str().expect("payload path");
    assert_eq!(pending["woken"].as_bool(), Some(true));
    let payload = fs::read_to_string(payload_path).expect("decision payload");
    assert!(
        payload.contains("The retry path looks consistent"),
        "{payload}"
    );
    assert!(
        payload.contains("Explain why this deadline belongs"),
        "{payload}"
    );
    assert!(!payload.contains("BYSTANDER COMMENT"), "{payload}");
    assert!(!payload.contains(TOKEN), "{payload}");
    assert!(payload.contains(&candidate), "{payload}");

    let decision = fixture.decide("task-1", &candidate, 503, "merge");
    assert_eq!(decision["decision"].as_str(), Some("merge"));

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    let merges = merge_requests(&fixture);
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0]["body"]["sha"].as_str(), Some(candidate.as_str()));
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|entry| {
                entry["method"].as_str() == Some("PUT")
                    && entry["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("/merge"))
            })
            .count(),
        1
    );
    assert_eq!(fixture.delivery("task-1")["decision"]["decision"], "merge");
    assert_eq!(
        fixture.delivery("task-1")["reviews"][0]["state"],
        "COMMENTED"
    );
    assert_eq!(
        fs::read_to_string(fixture.path("hc-send.jsonl"))
            .expect("wake log")
            .lines()
            .count(),
        1,
        "the same review must not wake the orchestrator twice"
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    assert_eq!(merge_requests(&fixture).len(), 1);
}

#[test]
fn commented_merge_without_authority_ends_reviewed_and_preserves_the_review() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("commented", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_decision"),
        "{delivery}"
    );
    fixture.decide("task-1", &candidate, 503, "merge");

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("reviewed_pr"),
        "{delivery}"
    );
    assert!(merge_requests(&fixture).is_empty());
    assert_eq!(delivery["reviews"][0]["state"], "COMMENTED");
    assert_eq!(delivery["decision"]["decision"], "merge");
}

#[test]
fn loopback_service_accepts_a_repair_decision_and_preserves_the_commented_fact() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", false);
    fixture.codex(&format!(
        "{}cd \"$cd_path\"\nenv | sort > \"$TMPDIR/worker-env.txt\"\nprintf 'repair\\n' >> README.md\ngit add README.md\ngit commit -q -m repair\n",
        default_codex()
    ));
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.review_comments(&candidate);
    fixture.reviews(
        7,
        vec![review("commented", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_decision"),
        "{delivery}"
    );

    let service = Service::start(&fixture);
    let health = service.get("/health");
    assert_eq!(health["status"], "ok");
    let observed = service.get("/tasks/task-1/delivery");
    assert_eq!(observed["state"], "awaiting_decision");
    let pending = service.get("/tasks/task-1/decision");
    assert_eq!(pending["reviewId"].as_i64(), Some(503));
    assert_eq!(
        service.decide_with("task-1", &candidate, 503, "repair", None, None),
        Err(401)
    );
    assert_eq!(
        service.decide_with(
            "task-1",
            &candidate,
            503,
            "repair",
            Some("wrong-token"),
            None
        ),
        Err(401)
    );
    assert_eq!(
        service.decide_with(
            "task-1",
            &candidate,
            503,
            "repair",
            Some(ORCHESTRATOR_TOKEN),
            Some("https://evil.example")
        ),
        Err(403)
    );
    let decision = service
        .decide_with(
            "task-1",
            &candidate,
            503,
            "repair",
            Some(ORCHESTRATOR_TOKEN),
            Some("http://127.0.0.1:7777"),
        )
        .expect("authorized decision");
    assert_eq!(decision["decision"], "repair");
    drop(service);

    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(
        delivery["state"].as_str(),
        Some("awaiting_review"),
        "{delivery}"
    );
    let repaired = fixture.remote_head("usine/task-1").expect("repaired head");
    assert_ne!(repaired, candidate);
    assert_eq!(delivery["prNumber"].as_u64(), Some(7));
    assert!(merge_requests(&fixture).is_empty());

    let briefs = fixture.briefs();
    assert_eq!(briefs.len(), 2);
    let repair_brief = fs::read_to_string(&briefs[1]).expect("repair brief");
    assert!(
        repair_brief.contains("The retry path looks consistent"),
        "{repair_brief}"
    );
    assert!(
        repair_brief.contains("Explain why this deadline belongs"),
        "{repair_brief}"
    );
    assert!(
        !repair_brief.contains("BYSTANDER COMMENT"),
        "{repair_brief}"
    );
    assert!(!repair_brief.contains(TOKEN), "{repair_brief}");

    let delivery = fixture.delivery("task-1");
    assert_eq!(delivery["reviews"][0]["state"], "COMMENTED");
    assert_eq!(delivery["decision"]["decision"], "repair");
    assert_eq!(fixture.briefs().len(), 2);
}

#[test]
fn keeps_delivery_credentials_out_of_worker_brief_and_repository_config() {
    let fixture = Fixture::new();
    let candidate = fixture.prepare("task-1", true);
    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("commented", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"], "awaiting_decision");

    let hc_run = fs::read_to_string(fixture.path("hc-run.jsonl")).expect("hc run log");
    let hc_send = fs::read_to_string(fixture.path("hc-send.jsonl")).expect("hc send log");
    let repo_config =
        fs::read_to_string(fixture.repository.join(".git/config")).expect("repository config");
    assert!(!hc_run.contains(TOKEN), "{hc_run}");
    assert!(!hc_send.contains(TOKEN), "{hc_send}");
    assert!(!repo_config.contains(TOKEN), "{repo_config}");
    for brief in fixture.briefs() {
        let contents = fs::read_to_string(brief).expect("brief");
        assert!(!contents.contains(TOKEN), "{contents}");
    }
    let payload = delivery["pendingDecision"]["payloadPath"]
        .as_str()
        .expect("payload path");
    assert!(
        !fs::read_to_string(payload)
            .expect("payload")
            .contains(TOKEN)
    );
}

#[test]
fn requires_a_delivery_credential_before_any_push_or_review_request() {
    let fixture = Fixture::new();
    fixture.register();
    fixture.configure_checks();
    fixture.configure_delivery(&fixture.trusted_actor(), &["ci/test"], None);
    fixture.submit("task-1", true);
    let _ = success(fixture.activate("task-1"));

    let error = failure(fixture.usine_without_token(&["task", "deliver", "task-1"]));
    assert!(error.contains("delivery credential"), "{error}");
    assert_eq!(fixture.remote_head("usine/task-1"), None);
    assert!(fixture.requests().is_empty());
}

#[test]
fn fills_github_coordinates_later_and_delivers_the_original_task() {
    let fixture = Fixture::new();
    let local = fixture.register_local();
    assert!(local.get("owner").is_none());
    fixture.configure_checks();
    fixture.configure_delivery(&fixture.trusted_actor(), &["ci/test"], None);
    fixture.submit("task-1", true);
    let activation = success(fixture.activate("task-1"));
    let candidate = activation["candidateSha"]
        .as_str()
        .expect("candidate")
        .to_owned();

    let filled = fixture.fill_github_coordinates();
    assert_eq!(filled["id"].as_str(), Some("repo-main"));
    assert_eq!(filled["path"], local["path"]);
    assert_eq!(filled["writerIdentity"], local["writerIdentity"]);
    assert_eq!(filled["owner"].as_str(), Some("acme"));
    assert_eq!(
        success(fixture.usine(&["task", "get", "task-1"]))["id"].as_str(),
        Some("task-1")
    );

    fixture.seed_pull(7, "usine/task-1", false, &candidate, true);
    fixture.reviews(
        7,
        vec![review("approved", &candidate, &fixture.trusted_actor())],
    );
    fixture.check_runs(
        &candidate,
        vec![check("ci/test", &candidate, "completed", Some("success"))],
    );
    let delivery = success(fixture.deliver("task-1"));
    assert_eq!(delivery["state"].as_str(), Some("merged"), "{delivery}");
    assert_eq!(delivery["candidateSha"].as_str(), Some(candidate.as_str()));
}

#[test]
fn refuses_a_non_loopback_service_binding() {
    let fixture = Fixture::new();
    let error = failure(fixture.usine(&["serve", "--listen", "0.0.0.0:0"]));
    assert!(error.contains("not loopback"), "{error}");
}
