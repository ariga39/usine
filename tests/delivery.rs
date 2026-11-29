use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const STALE_ONE: &str = "1111111111111111111111111111111111111111";
const STALE_TWO: &str = "2222222222222222222222222222222222222222";
const STALE_THREE: &str = "3333333333333333333333333333333333333333";
const STALE_OTHER: &str = "dddddddddddddddddddddddddddddddddddddddd";

struct Harness {
    temporary: TempDir,
    state_dir: PathBuf,
    repository: PathBuf,
    base_sha: String,
    bin: PathBuf,
    home: PathBuf,
    hc_state: PathBuf,
    implementer: String,
    gh_state: PathBuf,
    fake_gh: PathBuf,
    orchestrator_log: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let temporary = TempDir::new().expect("temp dir");
        let repository = temporary.path().join("repository");
        let bin = temporary.path().join("bin");
        let home = temporary.path().join("home");
        let hc_state = temporary.path().join("hc");
        let remote = temporary.path().join("remote.git");
        fs::create_dir_all(&repository).expect("repository");
        fs::create_dir_all(&bin).expect("bin");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&hc_state).expect("hc state");

        init_repository(&repository);
        let base_sha = git_output(&repository, &["rev-parse", "HEAD"]);
        git_output(
            &repository,
            &["init", "--bare", remote.to_str().expect("remote path")],
        );
        git_output(
            &repository,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("remote path"),
            ],
        );
        git_output(&repository, &["push", "-q", "origin", "main"]);

        write_program(&bin.join("hc"), FAKE_HC);
        write_program(&bin.join("fake-agent"), FAKE_AGENT);
        let fake_gh = bin.join("fake-gh");
        fs::write(&fake_gh, FAKE_GH).expect("fake gh");
        let mut permissions = fs::metadata(&fake_gh)
            .expect("fake gh metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_gh, permissions).expect("fake gh permissions");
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
            state_dir: temporary.path().join("state"),
            repository,
            base_sha,
            bin,
            home,
            hc_state,
            implementer,
            gh_state: temporary.path().join("gh-state.json"),
            fake_gh,
            orchestrator_log: temporary.path().join("orchestrator.log"),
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
            .env("USINE_GH", &self.fake_gh)
            .env("GH_FAKE_STATE", &self.gh_state)
            .env("HC_FAKE_STATE", &self.hc_state)
            .env("HOME", &self.home)
            .env("PATH", path)
            .env("GH_TOKEN", "forge-secret")
            .env("GITHUB_TOKEN", "forge-secret-2")
            .env("SSH_AUTH_SOCK", "/tmp/agent.sock")
            .env("GIT_ASKPASS", "/tmp/askpass")
            .env_remove("USINE_STATE_DIR")
            .env_remove("XDG_STATE_HOME")
            .env_remove("USINE_ORCHESTRATOR");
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

    fn register(&self, trust: Value, checks: Value) {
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
                    "command": "test -f agent-output.txt",
                    "timeoutMs": 10000
                },
                "acceptanceChecks": [{
                    "id": "head",
                    "command": "git rev-parse HEAD > \"$HOME/check-head.txt\"",
                    "timeoutMs": 10000
                }],
                "trustedReviewers": trust,
                "pipelineChecks": checks,
                "mergeMethod": "merge"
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

    fn register_bot_trust(&self) {
        self.register(
            json!([{
                "kind": "bot",
                "id": 900000001,
                "login": "fixture-ai-reviewers[bot]"
            }]),
            json!(["Verify"]),
        );
    }

    fn submit(&self, task_id: &str, merge: bool) {
        let document = self.path(&format!("{task_id}.json"));
        fs::write(
            &document,
            serde_json::to_vec(&json!({
                "id": task_id,
                "repositoryId": "alpha",
                "baseSha": self.base_sha,
                "instructions": "Create the implementation output and commit it.",
                "acceptance": ["The project check passes"],
                "nonGoals": ["No deployment"],
                "authorization": { "merge": merge }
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

    fn check_candidate(&self, task_id: &str) -> String {
        self.run_json(&["--json", "task", "activate", task_id]);
        let settled = self.run_json(&["--json", "task", "settle", task_id]);
        settled["activation"]["candidateSha"]
            .as_str()
            .expect("candidate")
            .to_owned()
    }

    fn write_github(&self, value: &Value) {
        fs::write(
            &self.gh_state,
            serde_json::to_vec_pretty(value).expect("gh state json"),
        )
        .expect("write gh state");
    }

    fn read_github(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.gh_state).expect("gh state"))
            .expect("parse gh state")
    }

    fn prepare_github(&self, candidate: &str, reviews: Value, review_comments: Value) {
        self.write_github(&json!({
            "owner": "acme",
            "repo": "alpha",
            "head_sha": candidate,
            "pull_requests": [],
            "reviews": reviews,
            "review_comments": review_comments,
            "check_runs": [{
                "id": 1001,
                "name": "Verify",
                "head_sha": candidate,
                "status": "completed",
                "conclusion": "success"
            }],
            "statuses": [],
            "issue_comments": [],
            "merge_calls": [],
            "api_calls": [],
            "apps": {
                "fixture-app-reviewers": { "id": 7000001 }
            }
        }));
    }

    fn advance_to_candidate(&self, candidate: &str) {
        let mut state = self.read_github();
        state["head_sha"] = json!(candidate);
        if let Some(pulls) = state["pull_requests"].as_array_mut() {
            for pull in pulls {
                if pull["state"] == "open" {
                    pull["head"]["sha"] = json!(candidate);
                }
            }
        }
        if let Some(runs) = state["check_runs"].as_array_mut() {
            for run in runs {
                run["head_sha"] = json!(candidate);
            }
        }
        self.write_github(&state);
    }

    fn set_check_result(&self, status: &str, conclusion: Option<&str>) {
        let mut state = self.read_github();
        let head = state["head_sha"].clone();
        state["check_runs"] = json!([{
            "id": 1002,
            "name": "Verify",
            "head_sha": head,
            "status": status,
            "conclusion": conclusion
        }]);
        self.write_github(&state);
    }

    fn sql(&self, statement: &str) {
        let connection = usine::db::open(&self.state_dir).expect("state database");
        connection
            .execute_batch(statement)
            .expect("execute test SQL");
    }

    fn reset_task_to_checked(&self) {
        self.sql("UPDATE tasks SET status = 'checked' WHERE id = 'task-1';");
    }

    fn orchestrator_retry_command(&self, marker: &Path, log: &Path) -> Command {
        let script = self.path("fail-once-orchestrator.sh");
        write_program(
            &script,
            "#!/bin/sh\nset -eu\n\
             if [ ! -f \"$ORCH_FAIL_ONCE_MARK\" ]; then\n\
               : > \"$ORCH_FAIL_ONCE_MARK\"\n\
               exit 7\n\
             fi\n\
             printf '%s\\n' \"$1\" >> \"$ORCH_LOG\"\n",
        );
        let config = serde_json::to_string(&json!({
            "program": script,
            "args": ["{prompt}"]
        }))
        .expect("orchestrator config");
        let mut command = self.command();
        command
            .env("USINE_ORCHESTRATOR", config)
            .env("ORCH_FAIL_ONCE_MARK", marker)
            .env("ORCH_LOG", log);
        command
    }

    fn missing_orchestrator_command(&self) -> Command {
        let config = serde_json::to_string(&json!({
            "program": "/definitely/not/a/usine-orchestrator",
            "args": ["{prompt}"]
        }))
        .expect("orchestrator config");
        let mut command = self.command();
        command.env("USINE_ORCHESTRATOR", config);
        command
    }

    fn remote_branch(&self, branch: &str) -> Option<String> {
        let remote = self.path("remote.git");
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(remote)
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .output()
            .expect("inspect remote branch");
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn deliver(&self, task_id: &str) -> Output {
        self.run(&["--json", "task", "deliver", task_id])
    }

    fn orchestrator_command(&self, log: &Path) -> Command {
        let mut command = self.command();
        let config = serde_json::to_string(&json!({
            "program": "/bin/sh",
            "args": ["-c", "printf '%s' \"$0\" > \"$1\"", "{prompt}", log]
        }))
        .expect("orchestrator config");
        command.env("USINE_ORCHESTRATOR", config);
        command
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

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/reviews")
        .join(name);
    serde_json::from_slice(&fs::read(path).expect("fixture")).expect("fixture json")
}

fn set_commit(reviews: &mut Value, index: usize, sha: &str) {
    reviews[index]["commit_id"] = json!(sha);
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

#[test]
fn approved_without_merge_authority_ends_at_a_reviewed_pr_once() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr511-multi-head.json");
    set_commit(&mut reviews, 0, STALE_ONE);
    set_commit(&mut reviews, 1, STALE_TWO);
    set_commit(&mut reviews, 2, STALE_THREE);
    set_commit(&mut reviews, 3, &candidate);
    harness.prepare_github(&candidate, reviews, json!([]));

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "reviewed_pr");
    assert_eq!(delivered["delivery"]["state"], "reviewed_pr");
    assert_eq!(delivered["delivery"]["reviewState"], "approved");
    assert_eq!(delivered["lease"], Value::Null);
    assert_eq!(
        harness.remote_branch("usine/task-1").as_deref(),
        Some(candidate.as_str())
    );

    let state = harness.read_github();
    assert_eq!(
        state["merge_calls"].as_array().expect("merge calls").len(),
        0
    );
    let comments = state["issue_comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 1);
    let body = comments[0]["body"].as_str().expect("comment body");
    assert!(body.contains(&format!("sha={candidate}")));
    assert!(body.contains("review=9100000004"));
    assert!(body.contains("Merge authority from the admitted Task contract: no"));

    let repeated = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(repeated["status"], "reviewed_pr");
    let state = harness.read_github();
    assert_eq!(
        state["issue_comments"].as_array().expect("comments").len(),
        1
    );
}

#[test]
fn approved_with_merge_authority_merges_the_expected_head() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", true);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr511-multi-head.json");
    set_commit(&mut reviews, 0, STALE_ONE);
    set_commit(&mut reviews, 1, STALE_TWO);
    set_commit(&mut reviews, 2, STALE_THREE);
    set_commit(&mut reviews, 3, &candidate);
    harness.prepare_github(&candidate, reviews, json!([]));

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "merged");
    assert_eq!(delivered["delivery"]["state"], "merged");
    let merge_sha = delivered["delivery"]["mergedCommitSha"]
        .as_str()
        .expect("merge sha");
    assert_eq!(merge_sha.len(), 40);

    let state = harness.read_github();
    let calls = state["merge_calls"].as_array().expect("merge calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["sha"], candidate);
    assert_eq!(calls[0]["merge_method"], "merge");
}

#[test]
fn merged_reentry_requires_the_persisted_candidate_head_and_review_clearance() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", true);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr511-multi-head.json");
    set_commit(&mut reviews, 0, STALE_ONE);
    set_commit(&mut reviews, 1, STALE_TWO);
    set_commit(&mut reviews, 2, STALE_THREE);
    set_commit(&mut reviews, 3, &candidate);
    harness.prepare_github(&candidate, reviews, json!([]));

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "merged");
    assert_eq!(
        harness.read_github()["merge_calls"]
            .as_array()
            .expect("merge calls")
            .len(),
        1
    );

    // Simulate a crash after GitHub merged but before the Task terminal write.
    harness.reset_task_to_checked();
    let reentered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(reentered["status"], "merged");
    assert_eq!(
        harness.read_github()["merge_calls"]
            .as_array()
            .expect("merge calls")
            .len(),
        1,
        "re-entry must converge on the observed merge effect"
    );

    harness.reset_task_to_checked();
    let mut state = harness.read_github();
    state["pull_requests"][0]["head"]["sha"] = json!(STALE_OTHER);
    harness.write_github(&state);
    let mismatch = harness.deliver("task-1");
    assert_failure_code(&mismatch, "merged_pull_request_mismatch");

    let mut state = harness.read_github();
    state["pull_requests"][0]["head"]["sha"] = json!(candidate);
    harness.write_github(&state);
    harness.reset_task_to_checked();
    harness.sql(
        "UPDATE task_deliveries SET state = 'pushed', review_id = NULL, review_state = NULL \
         WHERE task_id = 'task-1';",
    );
    let missing_clearance = harness.deliver("task-1");
    assert_failure_code(&missing_clearance, "merged_pull_request_mismatch");
}

#[test]
fn changes_requested_starts_one_repair_with_only_that_reviews_feedback() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr511-changes-requested.json");
    set_commit(&mut reviews, 0, &candidate);
    let mut comments = fixture("inline-comments.json");
    comments[0]["commit_id"] = json!(candidate);
    comments[1]["commit_id"] = json!(candidate);
    comments[2]["commit_id"] = json!(STALE_OTHER);
    harness.prepare_github(&candidate, reviews, comments);

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["activation"]["purpose"], "repair");
    assert_eq!(
        delivered["activation"]["reviewId"],
        json!(9_100_000_005_i64)
    );
    assert_eq!(delivered["activation"]["status"], "running");
    assert_eq!(delivered["activation"]["baseSha"], candidate);
    let terminal = delivered["activation"]["terminal"]
        .as_str()
        .expect("repair terminal");
    let labels = fs::read_to_string(harness.hc_state.join(terminal).join("labels"))
        .expect("repair terminal labels");
    assert!(labels.contains("usine=implementer"));
    assert!(labels.contains("usine-state="));
    assert!(labels.contains("usine-repository=alpha"));
    assert!(labels.contains("usine-repository-identity=acme/alpha"));
    assert!(labels.contains("usine-task=task-1"));
    assert!(labels.contains("usine-activation=2"));

    let brief_path = harness.state_dir.join("briefs/task-1/2/brief.md");
    let brief = fs::read_to_string(&brief_path).expect("repair brief");
    assert!(brief.contains("REPAIR_MARKER"));
    assert!(brief.contains("This activation repairs the Candidate"));
    assert!(!brief.contains("BYSTANDER_MARKER"));
    assert!(!brief.contains("STALE_MARKER"));

    let repeated = harness.deliver("task-1");
    assert_failure_code(&repeated, "delivery_requires_checked_candidate");
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["number"], 2);
}

#[test]
fn commented_review_wakes_once_and_a_merge_decision_respects_frozen_authority() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", true);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr503-commented.json");
    set_commit(&mut reviews, 0, &candidate);
    set_commit(&mut reviews, 1, STALE_OTHER);
    harness.prepare_github(&candidate, reviews, json!([]));

    let output = harness
        .orchestrator_command(&harness.orchestrator_log)
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&output, "decision_pending");
    let first_prompt = fs::read_to_string(&harness.orchestrator_log).expect("wake log");
    assert!(first_prompt.contains(&candidate));
    assert!(first_prompt.contains("Review ID: 9100000006"));
    assert!(first_prompt.contains("Merge authorized by the admitted Task contract: yes"));

    let output = harness
        .orchestrator_command(&harness.orchestrator_log)
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&output, "decision_pending");
    assert_eq!(
        fs::read_to_string(&harness.orchestrator_log)
            .expect("wake log")
            .matches("Review ID: 9100000006")
            .count(),
        1,
        "the same SHA and review ID must wake once"
    );

    let decided = harness.run_json(&[
        "--json",
        "task",
        "decide",
        "task-1",
        "--candidate-sha",
        &candidate,
        "--review-id",
        "9100000006",
        "--decision",
        "merge",
    ]);
    assert_eq!(decided["delivery"]["decision"], "merge");
    assert_eq!(decided["delivery"]["decisionSource"], "operator");

    let repeated = harness.run_json(&[
        "--json",
        "task",
        "decide",
        "task-1",
        "--candidate-sha",
        &candidate,
        "--review-id",
        "9100000006",
        "--decision",
        "merge",
    ]);
    assert_eq!(repeated["delivery"]["decision"], "merge");

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "merged");
    let state = harness.read_github();
    assert_eq!(
        state["merge_calls"].as_array().expect("merge calls").len(),
        1
    );
    let comments = state["issue_comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 1);
    let body = comments[0]["body"].as_str().expect("comment body");
    assert!(body.contains("(commented)"));
    assert!(body.contains("Review decision: `merge`"));
}

#[test]
fn commented_merge_decision_without_authority_ends_at_a_reviewed_pr() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr503-commented.json");
    set_commit(&mut reviews, 0, &candidate);
    set_commit(&mut reviews, 1, STALE_OTHER);
    harness.prepare_github(&candidate, reviews, json!([]));

    let output = harness.deliver("task-1");
    assert_failure_code(&output, "decision_pending");
    let _ = harness.run_json(&[
        "--json",
        "task",
        "decide",
        "task-1",
        "--candidate-sha",
        &candidate,
        "--review-id",
        "9100000006",
        "--decision",
        "merge",
    ]);
    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "reviewed_pr");
    assert_eq!(
        harness.read_github()["merge_calls"]
            .as_array()
            .expect("merge calls")
            .len(),
        0
    );
}

#[test]
fn commented_repair_decision_reuses_the_same_pull_request_for_the_new_candidate() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let first_candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr503-commented.json");
    set_commit(&mut reviews, 0, &first_candidate);
    set_commit(&mut reviews, 1, STALE_OTHER);
    harness.prepare_github(&first_candidate, reviews, json!([]));

    let output = harness.deliver("task-1");
    assert_failure_code(&output, "decision_pending");
    let _ = harness.run_json(&[
        "--json",
        "task",
        "decide",
        "task-1",
        "--candidate-sha",
        &first_candidate,
        "--review-id",
        "9100000006",
        "--decision",
        "repair",
    ]);
    let repaired = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(repaired["activation"]["purpose"], "repair");
    assert_eq!(repaired["activation"]["reviewId"], json!(9_100_000_006_i64));
    assert_eq!(repaired["activation"]["baseSha"], first_candidate);

    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    let second_candidate = settled["activation"]["candidateSha"]
        .as_str()
        .expect("second candidate")
        .to_owned();
    assert_ne!(second_candidate, first_candidate);
    let reference = usine::workspace::candidate_ref(&second_candidate);
    assert_eq!(
        git_output(&harness.repository, &["rev-parse", &reference]),
        second_candidate
    );

    harness.advance_to_candidate(&second_candidate);
    let mut state = harness.read_github();
    state["reviews"] = json!([]);
    harness.write_github(&state);

    let output = harness.deliver("task-1");
    assert_failure_code(&output, "review_pending");
    let state = harness.read_github();
    assert_eq!(
        state["pull_requests"].as_array().expect("pulls").len(),
        1,
        "repair must reuse the Task pull request"
    );
    assert_eq!(
        harness.remote_branch("usine/task-1").as_deref(),
        Some(second_candidate.as_str())
    );
}

#[test]
fn failing_selected_checks_do_not_suppress_changes_requested_repair() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr511-changes-requested.json");
    set_commit(&mut reviews, 0, &candidate);
    harness.prepare_github(&candidate, reviews, json!([]));
    harness.set_check_result("completed", Some("failure"));

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["activation"]["purpose"], "repair");
    assert_eq!(
        delivered["activation"]["reviewId"],
        json!(9_100_000_005_i64)
    );
}

#[test]
fn failing_selected_checks_still_wake_but_block_a_merge_decision() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", true);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr503-commented.json");
    set_commit(&mut reviews, 0, &candidate);
    set_commit(&mut reviews, 1, STALE_OTHER);
    harness.prepare_github(&candidate, reviews, json!([]));
    harness.set_check_result("completed", Some("failure"));

    let output = harness
        .orchestrator_command(&harness.orchestrator_log)
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&output, "decision_pending");
    let prompt = fs::read_to_string(&harness.orchestrator_log).expect("wake log");
    assert!(prompt.contains("Verify: failure"));
    assert!(prompt.contains("Review ID: 9100000006"));

    let _ = harness.run_json(&[
        "--json",
        "task",
        "decide",
        "task-1",
        "--candidate-sha",
        &candidate,
        "--review-id",
        "9100000006",
        "--decision",
        "merge",
    ]);

    let blocked = harness.deliver("task-1");
    assert_failure_code(&blocked, "delivery_checks_failed");
    let state = harness.read_github();
    assert_eq!(
        state["merge_calls"].as_array().expect("merge calls").len(),
        0
    );
    assert_eq!(
        state["issue_comments"].as_array().expect("comments").len(),
        0,
        "approval evidence must wait for passing checks"
    );

    harness.set_check_result("completed", Some("success"));
    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "merged");
    assert_eq!(
        harness.read_github()["merge_calls"]
            .as_array()
            .expect("merge calls")
            .len(),
        1
    );
}

#[test]
fn a_failed_wake_is_retryable_and_success_deduplicates_later_attempts() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("pr503-commented.json");
    set_commit(&mut reviews, 0, &candidate);
    set_commit(&mut reviews, 1, STALE_OTHER);
    harness.prepare_github(&candidate, reviews, json!([]));

    let missing = harness
        .missing_orchestrator_command()
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&missing, "orchestrator_unavailable");

    let marker = harness.path("wake-once.marker");
    let log = harness.path("wake-retry.log");
    let failed = harness
        .orchestrator_retry_command(&marker, &log)
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&failed, "orchestrator_failed");
    assert!(!log.exists());

    let succeeded = harness
        .orchestrator_retry_command(&marker, &log)
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&succeeded, "decision_pending");
    let first = fs::read_to_string(&log).expect("wake log");
    assert_eq!(first.matches("Review ID: 9100000006").count(), 1);

    let repeated = harness
        .orchestrator_retry_command(&marker, &log)
        .args(["--json", "task", "deliver", "task-1"])
        .output()
        .expect("run usine");
    assert_failure_code(&repeated, "decision_pending");
    assert_eq!(
        fs::read_to_string(&log)
            .expect("wake log")
            .matches("Review ID: 9100000006")
            .count(),
        1,
        "a completed wake must not repeat for the same SHA and review ID"
    );
}

#[test]
fn missing_trust_blocks_delivery_before_push_or_pr() {
    let harness = Harness::new();
    harness.register(json!([]), json!(["Verify"]));
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");
    harness.prepare_github(&candidate, json!([]), json!([]));

    let output = harness.deliver("task-1");
    assert_failure_code(&output, "trust_not_configured");
    assert_eq!(harness.remote_branch("usine/task-1"), None);
    assert_eq!(
        harness.read_github()["api_calls"]
            .as_array()
            .expect("api calls")
            .len(),
        0
    );
}

#[test]
fn green_checks_without_a_trusted_review_do_not_approve_delivery() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", true);
    let candidate = harness.check_candidate("task-1");
    harness.prepare_github(&candidate, json!([]), json!([]));

    let output = harness.deliver("task-1");
    assert_failure_code(&output, "review_pending");
    let state = harness.read_github();
    assert_eq!(
        state["merge_calls"].as_array().expect("merge calls").len(),
        0
    );
    assert_eq!(
        state["issue_comments"].as_array().expect("comments").len(),
        0
    );
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["delivery"]["state"], "awaiting_review");
    assert_eq!(task["delivery"]["checks"][0]["state"], "success");
}

#[test]
fn non_fast_forward_push_is_rejected_without_a_pull_request() {
    let harness = Harness::new();
    harness.register_bot_trust();
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");
    harness.prepare_github(&candidate, json!([]), json!([]));

    git_checked(
        &harness.repository,
        &["checkout", "-q", "--orphan", "unrelated"],
    );
    fs::write(harness.repository.join("unrelated.txt"), "unrelated\n").expect("unrelated");
    git_checked(&harness.repository, &["add", "unrelated.txt"]);
    git_checked(&harness.repository, &["commit", "-q", "-m", "Unrelated"]);
    git_checked(
        &harness.repository,
        &["push", "-q", "origin", "unrelated:refs/heads/usine/task-1"],
    );
    git_checked(&harness.repository, &["checkout", "-q", "main"]);

    let output = harness.deliver("task-1");
    assert_failure_code(&output, "git_push_rejected");
    let state = harness.read_github();
    assert_eq!(
        state["pull_requests"].as_array().expect("pulls").len(),
        0,
        "no PR may be created after a rejected push"
    );
    assert_eq!(state["api_calls"].as_array().expect("api calls").len(), 0);
}

#[test]
fn app_trust_resolves_a_canonical_bot_login_through_bounded_metadata() {
    let harness = Harness::new();
    harness.register(
        json!([{
            "kind": "app",
            "id": 7000001,
            "login": "fixture-app-reviewers[bot]"
        }]),
        json!(["Verify"]),
    );
    harness.submit("task-1", false);
    let candidate = harness.check_candidate("task-1");

    let mut reviews = fixture("app-attributed-approved.json");
    set_commit(&mut reviews, 0, &candidate);
    reviews[0]["performed_via_github_app"] = Value::Null;
    harness.prepare_github(&candidate, reviews, json!([]));

    let delivered = harness.run_json(&["--json", "task", "deliver", "task-1"]);
    assert_eq!(delivered["status"], "reviewed_pr");
    let state = harness.read_github();
    assert!(
        state["api_calls"]
            .as_array()
            .expect("api calls")
            .iter()
            .any(|call| call["route"] == "apps/fixture-app-reviewers")
    );
}

#[test]
fn loopback_http_serves_health_and_task_resources() {
    let harness = Harness::new();
    let mut child = harness
        .command()
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(stdout));
    let first = lines.next().expect("listening line").expect("line");
    let address = first
        .strip_prefix("usine listening on http://")
        .expect("listening address")
        .to_owned();
    let health = http_get(&address, "/health");
    assert_eq!(health.0, 200);
    assert_eq!(health.1["status"], "ok");
    let tasks = http_get(&address, "/tasks");
    assert_eq!(tasks.0, 200);
    assert_eq!(tasks.1, json!([]));
    let _ = child.kill();
    let _ = child.wait();
}

fn http_get(address: &str, path: &str) -> (u16, Value) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(address).expect("connect");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .expect("write request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    let (head, body) = response.split_once("\r\n\r\n").expect("response split");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .expect("status");
    let value = serde_json::from_str(body).expect("json body");
    (status, value)
}

const FAKE_GH: &str = include_str!("support/fake_gh.py");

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
  ( cd "$cwd" && "$@" ) > "$dir/output" 2>&1
  code=$?
  printf '%s' "$code" > "$dir/exit"
  : > "$dir/finished"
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
  if [ ! -f "$dir/finished" ]; then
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
env | sort > "$HOME/worker-env.txt"
brief=$(printf '%s\n' "$prompt" | sed -n 's/^Brief: //p' | head -n 1)
if [ -n "$brief" ] && [ -f "$brief" ]; then
  if grep -q 'NO_COMMIT' "$brief"; then
    exit 0
  fi
  if grep -q 'LEAVE_DIRTY' "$brief"; then
    printf 'dirty\n' > agent-output.txt
    exit 0
  fi
  cat "$brief" >> agent-output.txt
else
  printf 'agent output\n' > agent-output.txt
fi
git add -A
git -c user.name='Usine Test' -c user.email='usine@example.test' commit -q -m 'Implement task'
"#;
