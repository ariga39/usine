use std::sync::Arc;

use crate::codejob::{Engine, RunControl};
use crate::error::{Error, Result};
use crate::git;
use crate::github::{GitHubClient, PullRequestObservation};
use crate::reconcile::{self, Decision};
use crate::store::{
    self, CheckFact, CodeJobStatus, DeliveryJobKind, DeliveryObservation, DeliverySettings,
    PullRequestFact, ReviewFact, Task, TaskStatus,
};

const MAX_FAILURE_LENGTH: usize = 8192;

/// Host-only delivery executor for publication, observation, and merge.
pub struct DeliveryRuntime {
    engine: Arc<Engine>,
    client: Option<GitHubClient>,
    push_base: String,
}

impl DeliveryRuntime {
    pub fn new(engine: Arc<Engine>) -> Result<Self> {
        Ok(Self {
            engine,
            client: GitHubClient::from_environment()?,
            push_base: "https://github.com".to_owned(),
        })
    }

    #[cfg(test)]
    fn with_client(engine: Arc<Engine>, client: GitHubClient, push_base: String) -> Self {
        Self {
            engine,
            client: Some(client),
            push_base: push_base.trim_end_matches('/').to_owned(),
        }
    }

    /// A runtime without host credentials; delivery actions fail closed at use.
    pub fn with_disabled(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            client: None,
            push_base: "https://github.com".to_owned(),
        }
    }

    fn client(&self) -> Result<&GitHubClient> {
        self.client.as_ref().ok_or_else(|| {
            Error::unavailable(format!(
                "GitHub delivery token is not configured in {}",
                "USINE_GITHUB_TOKEN"
            ))
        })
    }

    fn remote_url(&self, settings: &DeliverySettings) -> String {
        format!(
            "{}/{}/{}.git",
            self.push_base, settings.owner, settings.name
        )
    }

    fn token(&self) -> Option<String> {
        std::env::var("USINE_GITHUB_TOKEN")
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
    }

    /// Push the exact candidate without force and create or reuse its pull request.
    pub async fn publish(
        &self,
        task_id: i64,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        let (task, common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let job = self.engine.with(|connection| {
            store::start_delivery_job(
                connection,
                task.repository_id,
                task.id,
                DeliveryJobKind::Publish,
                expected_sha,
                task.pr_number,
            )
        });
        let job = match job {
            Ok(job) => job,
            Err(error) => return Err(error),
        };

        let result = self
            .publish_inner(&task, &common_dir, &settings, expected_sha, control)
            .await;
        match result {
            Ok(()) => {
                self.engine.with(|connection| {
                    store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
                })?;
                Ok(())
            }
            Err(error) => {
                let (status, record_failure) = stop_status(control);
                self.engine.with(|connection| {
                    store::finish_delivery_job(
                        connection,
                        job.id,
                        status,
                        record_failure
                            .then(|| truncate(error.to_string()))
                            .as_deref(),
                    )
                })?;
                if status == CodeJobStatus::Failed {
                    self.engine.with(|connection| {
                        store::fail_delivery_task(connection, task_id, &truncate(error.to_string()))
                    })?;
                    self.release_ownership(task_id);
                }
                Err(error)
            }
        }
    }

    async fn publish_inner(
        &self,
        task: &Task,
        common_dir: &str,
        settings: &DeliverySettings,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {} has no stable branch", task.id)))?;
        let pushed = git::push_candidate(
            common_dir,
            &self.remote_url(settings),
            expected_sha,
            branch,
            self.token().as_deref(),
            &control.cancel,
            &control.shutdown,
        )
        .await?;
        if pushed.is_none() {
            return Err(interrupted_error(control));
        }
        self.engine
            .with(|connection| store::record_task_published(connection, task.id, expected_sha))?;

        let client = self.client()?;
        let pull = match client
            .find_open_pull_request(
                &settings.owner,
                &settings.name,
                branch,
                &settings.base_branch,
            )
            .await?
        {
            Some(pull) => pull,
            None => match client
                .create_pull_request(
                    &settings.owner,
                    &settings.name,
                    branch,
                    &settings.base_branch,
                    &format!("Usine task {}", task.id),
                )
                .await
            {
                Ok(pull) => pull,
                Err(error) => {
                    // A concurrent retry may have created the pull request
                    // between our listing and creation; converge on it.
                    match client
                        .find_open_pull_request(
                            &settings.owner,
                            &settings.name,
                            branch,
                            &settings.base_branch,
                        )
                        .await?
                    {
                        Some(pull) => pull,
                        None => return Err(error),
                    }
                }
            },
        };
        self.record_pull_request(task.id, pull)
    }

    /// Finish as `reviewed_pr` after refreshing every current GitHub fact.
    pub async fn finish_reviewed(
        &self,
        task_id: i64,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        let (task, _common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let expected = Decision::FinishReviewedPr {
            task_id,
            expected_sha: expected_sha.to_owned(),
        };
        let pull = self.refresh(&task, &settings).await?;
        self.apply_refreshed_decision(task_id, &expected)?;
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {task_id} has no stable branch")))?;
        verify_open_pull(&pull, expected_sha, &settings.base_branch, branch)?;
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        self.engine
            .with(|connection| store::mark_task_reviewed_pr(connection, task_id))?;
        self.release_ownership(task_id);
        Ok(())
    }

    /// Confirm an exact already-merged PR after an interrupted successful merge.
    pub async fn confirm_merged(
        &self,
        task_id: i64,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        let (task, _common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let expected = Decision::ConfirmMerged { task_id };
        let pull = self.refresh(&task, &settings).await?;
        self.apply_refreshed_decision(task_id, &expected)?;
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {task_id} has no stable branch")))?;
        verify_merged_pull(&pull, expected_sha, &settings.base_branch, branch)?;
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        self.engine
            .with(|connection| store::mark_task_merged(connection, task_id))?;
        self.release_ownership(task_id);
        Ok(())
    }

    /// Merge with the expected SHA and respect GitHub repository rulesets.
    pub async fn merge(
        &self,
        task_id: i64,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
    ) -> Result<()> {
        let (task, _common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let expected = Decision::StartMergeJob {
            task_id,
            expected_sha: expected_sha.to_owned(),
            pr_number,
        };
        let pull = self.refresh(&task, &settings).await?;
        self.apply_refreshed_decision(task_id, &expected)?;
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {task_id} has no stable branch")))?;
        verify_open_pull(&pull, expected_sha, &settings.base_branch, branch)?;
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        let job = self.engine.with(|connection| {
            store::start_delivery_job(
                connection,
                task.repository_id,
                task.id,
                DeliveryJobKind::Merge,
                expected_sha,
                Some(pr_number),
            )
        })?;
        let result = self
            .merge_inner(&settings, expected_sha, pr_number, control)
            .await;
        match result {
            Ok(()) => {
                self.engine.with(|connection| {
                    store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
                })?;
                self.engine
                    .with(|connection| store::mark_task_merged(connection, task_id))?;
                self.release_ownership(task_id);
                Ok(())
            }
            Err(error) => {
                let (status, record_failure) = stop_status(control);
                self.engine.with(|connection| {
                    store::finish_delivery_job(
                        connection,
                        job.id,
                        status,
                        record_failure
                            .then(|| truncate(error.to_string()))
                            .as_deref(),
                    )
                })?;
                if status == CodeJobStatus::Failed {
                    self.engine.with(|connection| {
                        store::fail_delivery_task(connection, task_id, &truncate(error.to_string()))
                    })?;
                    self.release_ownership(task_id);
                }
                Err(error)
            }
        }
    }

    async fn merge_inner(
        &self,
        settings: &DeliverySettings,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
    ) -> Result<()> {
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        let client = self.client()?;
        client
            .merge_pull_request(&settings.owner, &settings.name, pr_number, expected_sha)
            .await
    }

    /// Fetch the complete current PR, reviews, and selected checks into SQLite.
    async fn refresh(
        &self,
        task: &Task,
        settings: &DeliverySettings,
    ) -> Result<PullRequestObservation> {
        let client = self.client()?;
        let number = task
            .pr_number
            .ok_or_else(|| Error::internal(format!("task {} has no pull request", task.id)))?;
        let pull = match client
            .get_pull_request(&settings.owner, &settings.name, number)
            .await
        {
            Ok(pull) => pull,
            Err(error) => {
                return Err(Error::busy(format!(
                    "cannot refresh task {} pull request: {error}",
                    task.id
                )));
            }
        };
        let reviews = match client
            .list_reviews(&settings.owner, &settings.name, number)
            .await
        {
            Ok(reviews) => reviews,
            Err(error) => {
                return Err(Error::busy(format!(
                    "cannot refresh task {} reviews: {error}",
                    task.id
                )));
            }
        };
        let runs = match client
            .list_check_runs(&settings.owner, &settings.name, &pull.head_sha)
            .await
        {
            Ok(runs) => runs,
            Err(error) => {
                return Err(Error::busy(format!(
                    "cannot refresh task {} checks: {error}",
                    task.id
                )));
            }
        };
        let reviews = reviews
            .into_iter()
            .map(|review| ReviewFact {
                review_id: review.id,
                sha: review.sha,
                state: review.state,
                author: review.author,
                body: truncate(review.body),
            })
            .collect::<Vec<_>>();
        let checks = selected_checks(settings, &pull.head_sha, &runs);
        self.engine.with(|connection| {
            store::replace_observations(connection, task.id, &pull.head_sha, &reviews, &checks)
        })?;
        self.record_pull_request(task.id, pull.clone())?;
        Ok(pull)
    }

    fn apply_refreshed_decision(&self, task_id: i64, expected: &Decision) -> Result<()> {
        let decision = self.refreshed_decision(task_id)?;
        if &decision == expected {
            return Ok(());
        }
        if let Decision::FailTask { failure, .. } = decision {
            self.engine
                .with(|connection| store::fail_delivery_task(connection, task_id, &failure))?;
            self.release_ownership(task_id);
            return Err(Error::conflict(failure));
        }
        Err(Error::busy(format!(
            "delivery facts changed for task {task_id}"
        )))
    }

    fn refreshed_decision(&self, task_id: i64) -> Result<Decision> {
        let snapshots = self
            .engine
            .with(|connection| store::reconciliation_snapshots(connection))?;
        let snapshot = snapshots
            .into_iter()
            .find(|snapshot| {
                snapshot
                    .delivery_task
                    .as_ref()
                    .is_some_and(|delivery| delivery.task.id == task_id)
            })
            .ok_or_else(|| Error::busy(format!("task {task_id} is no longer awaiting delivery")))?;
        Ok(reconcile::decide(&snapshot))
    }

    /// Poll every Task with an observed open pull request.
    pub async fn observe_all(&self) -> Result<()> {
        let Some(client) = self.client.as_ref() else {
            return Ok(());
        };
        let observations = self
            .engine
            .with(|connection| store::delivery_observations(connection))?;
        for observation in observations {
            if let Err(error) = self.observe(client, &observation).await {
                eprintln!(
                    "usine: cannot observe task {} pull request #{}: {error}",
                    observation.task_id, observation.pr_number
                );
            }
        }
        Ok(())
    }

    async fn observe(
        &self,
        client: &GitHubClient,
        observation: &DeliveryObservation,
    ) -> Result<()> {
        let pull = client
            .get_pull_request(
                &observation.settings.owner,
                &observation.settings.name,
                observation.pr_number,
            )
            .await?;
        let head_sha = pull.head_sha.clone();
        let reviews = client
            .list_reviews(
                &observation.settings.owner,
                &observation.settings.name,
                observation.pr_number,
            )
            .await?
            .into_iter()
            .map(|review| ReviewFact {
                review_id: review.id,
                sha: review.sha,
                state: review.state,
                author: review.author,
                body: truncate(review.body),
            })
            .collect::<Vec<_>>();
        let runs = client
            .list_check_runs(
                &observation.settings.owner,
                &observation.settings.name,
                &head_sha,
            )
            .await?;
        let checks = selected_checks(&observation.settings, &head_sha, &runs);
        self.engine.with(|connection| {
            store::replace_observations(
                connection,
                observation.task_id,
                &head_sha,
                &reviews,
                &checks,
            )
        })?;
        self.record_pull_request(observation.task_id, pull)?;
        Ok(())
    }

    fn record_pull_request(&self, task_id: i64, pull: PullRequestObservation) -> Result<()> {
        self.engine.with(|connection| {
            store::record_pull_request(
                connection,
                task_id,
                &PullRequestFact {
                    number: pull.number,
                    url: pull.url,
                    state: pull.state,
                    head_sha: pull.head_sha,
                    head_ref: pull.head_ref,
                    base_branch: pull.base_branch,
                    merged: pull.merged,
                },
            )
        })
    }

    fn delivery_context(
        &self,
        task_id: i64,
        expected_sha: &str,
    ) -> Result<(Task, String, DeliverySettings)> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, task_id))?;
        if task.status != TaskStatus::Checked || !task.delivery_pending {
            return Err(Error::conflict(format!(
                "task {task_id} is {} without pending delivery and cannot start delivery",
                task.status.as_str()
            )));
        }
        if task.candidate_sha.as_deref() != Some(expected_sha) {
            return Err(Error::conflict(format!(
                "task {task_id} candidate no longer matches the expected head"
            )));
        }
        let repository = self
            .engine
            .with(|connection| store::get_repository(connection, task.repository_id))?;
        let settings = task.delivery.clone().ok_or_else(|| {
            Error::invalid(format!(
                "task {task_id} has no bound GitHub delivery settings"
            ))
        })?;
        self.ensure_ownership(task_id, &repository.common_dir)?;
        Ok((task, repository.common_dir, settings))
    }

    /// Require this state directory to hold the repository's delivery claim.
    fn ensure_ownership(&self, task_id: i64, common_dir: &str) -> Result<()> {
        let _lock = match git::lock_repository(common_dir) {
            Ok(lock) => lock,
            Err(Error::Conflict(_)) => {
                return Err(Error::busy(format!(
                    "repository {common_dir} is busy with an active CodeJob"
                )));
            }
            Err(error) => return Err(error),
        };
        let owner = git::delivery_owner_id(self.engine.namespace(), task_id);
        match git::delivery_owner(common_dir)? {
            Some(existing) if existing == owner => Ok(()),
            Some(_) => Err(Error::busy(format!(
                "repository {common_dir} already has an active delivery Task"
            ))),
            None => match git::claim_delivery_owner(common_dir, &owner) {
                Ok(()) => Ok(()),
                Err(Error::Conflict(_)) => Err(Error::busy(format!(
                    "repository {common_dir} already has an active delivery Task"
                ))),
                Err(error) => Err(error),
            },
        }
    }

    fn release_ownership(&self, task_id: i64) {
        if let Err(error) = self.engine.release_delivery_ownership(task_id) {
            eprintln!("usine: cannot release delivery ownership for task {task_id}: {error}");
        }
    }
}

fn selected_checks(
    settings: &DeliverySettings,
    head_sha: &str,
    runs: &[crate::github::CheckObservation],
) -> Vec<CheckFact> {
    settings
        .checks
        .iter()
        .filter_map(|name| {
            runs.iter()
                .filter(|run| run.name == *name)
                .max_by_key(|run| run.id)
                .map(|run| CheckFact {
                    sha: head_sha.to_owned(),
                    name: run.name.clone(),
                    run_id: run.id,
                    status: run.status.clone(),
                    conclusion: run.conclusion.clone(),
                })
        })
        .collect()
}

fn verify_open_pull(
    pull: &PullRequestObservation,
    expected_sha: &str,
    base_branch: &str,
    branch: &str,
) -> Result<()> {
    if pull.merged || pull.state != "open" {
        return Err(Error::conflict(format!(
            "pull request #{} is not open and cannot finish delivery",
            pull.number
        )));
    }
    verify_pull_identity(pull, expected_sha, base_branch, branch)
}

fn verify_merged_pull(
    pull: &PullRequestObservation,
    expected_sha: &str,
    base_branch: &str,
    branch: &str,
) -> Result<()> {
    if !pull.merged || pull.state != "closed" {
        return Err(Error::conflict(format!(
            "pull request #{} is not merged at the expected head",
            pull.number
        )));
    }
    verify_pull_identity(pull, expected_sha, base_branch, branch)
}

fn verify_pull_identity(
    pull: &PullRequestObservation,
    expected_sha: &str,
    base_branch: &str,
    branch: &str,
) -> Result<()> {
    if pull.head_ref != branch {
        return Err(Error::conflict(format!(
            "pull request #{} head branch {} does not match task branch {branch}",
            pull.number, pull.head_ref
        )));
    }
    if pull.head_sha != expected_sha {
        return Err(Error::conflict(format!(
            "pull request #{} head {} no longer matches expected {expected_sha}",
            pull.number, pull.head_sha
        )));
    }
    if pull.base_branch != base_branch {
        return Err(Error::conflict(format!(
            "pull request #{} base {} no longer matches {base_branch}",
            pull.number, pull.base_branch
        )));
    }
    Ok(())
}

fn stop_status(control: &RunControl) -> (CodeJobStatus, bool) {
    if control.cancel.is_cancelled() {
        (CodeJobStatus::Cancelled, false)
    } else if control.shutdown.is_cancelled() {
        (CodeJobStatus::Interrupted, false)
    } else {
        (CodeJobStatus::Failed, true)
    }
}

fn interrupted_error(control: &RunControl) -> Error {
    if control.cancel.is_cancelled() {
        Error::conflict("task cancellation stopped delivery")
    } else {
        Error::conflict("daemon shutdown stopped delivery; the Task remains checked")
    }
}

fn truncate(value: String) -> String {
    if value.len() <= MAX_FAILURE_LENGTH {
        return value;
    }
    let mut end = MAX_FAILURE_LENGTH;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, put};
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    use super::DeliveryRuntime;
    use crate::codejob::{Engine, RunControl};
    use crate::github::GitHubClient;
    use crate::store::{
        self, CodeJobStatus, DeliverySettings, TaskAuthorization, TaskStatus, admit_task,
        finish_code_job, record_code_job_candidate, register_repository, start_code_job,
    };

    #[derive(Clone)]
    struct FakeGitHub {
        base: Arc<Mutex<String>>,
        head_sha: Arc<Mutex<String>>,
        pulls: Arc<Mutex<Vec<Value>>>,
        reviews: Arc<Mutex<Vec<Value>>>,
        checks: Arc<Mutex<Vec<Value>>>,
        fail_reviews: Arc<AtomicBool>,
        creates: Arc<AtomicUsize>,
        merges: Arc<Mutex<Vec<Value>>>,
    }

    async fn list_pulls(State(state): State<FakeGitHub>) -> Json<Value> {
        Json(Value::Array(state.pulls.lock().expect("pulls").clone()))
    }

    async fn list_reviews(State(state): State<FakeGitHub>) -> (StatusCode, Json<Value>) {
        if state.fail_reviews.load(Ordering::SeqCst) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "reviews unavailable" })),
            );
        }
        (
            StatusCode::OK,
            Json(Value::Array(state.reviews.lock().expect("reviews").clone())),
        )
    }

    async fn list_checks(State(state): State<FakeGitHub>) -> Json<Value> {
        Json(json!({
            "check_runs": state.checks.lock().expect("checks").clone(),
        }))
    }

    async fn create_pull(
        State(state): State<FakeGitHub>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        state.creates.fetch_add(1, Ordering::SeqCst);
        let pull = json!({
            "number": 1,
            "html_url": format!("{}/pull/1", state.base.lock().expect("base")),
            "state": "open",
            "merged": false,
            "head": {
                "sha": state.head_sha.lock().expect("head").clone(),
                "ref": body["head"].as_str().unwrap_or("usine/test-namespace/task-1"),
            },
            "base": {
                "sha": state.head_sha.lock().expect("head").clone(),
                "ref": body["base"].as_str().unwrap_or("main"),
            },
        });
        *state.pulls.lock().expect("pulls") = vec![pull.clone()];
        (StatusCode::CREATED, Json(pull))
    }

    async fn get_pull(State(state): State<FakeGitHub>) -> (StatusCode, Json<Value>) {
        match state.pulls.lock().expect("pulls").first().cloned() {
            Some(pull) => (StatusCode::OK, Json(pull)),
            None => (
                StatusCode::NOT_FOUND,
                Json(json!({ "message": "not found" })),
            ),
        }
    }

    async fn merge_pull(
        State(state): State<FakeGitHub>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        state.merges.lock().expect("merges").push(body);
        (StatusCode::OK, Json(json!({ "merged": true })))
    }

    fn git(path: &Path, arguments: &[&str]) -> String {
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

    fn init_repository(path: &Path) -> (String, String) {
        std::fs::create_dir_all(path).expect("repository directory");
        git(path, &["init", "-q", "-b", "main"]);
        std::fs::write(path.join("README.md"), "base\n").expect("file");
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
                "base",
            ],
        );
        let base = git(path, &["rev-parse", "HEAD"]);
        std::fs::write(path.join("README.md"), "candidate\n").expect("file");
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
                "candidate",
            ],
        );
        let candidate = git(path, &["rev-parse", "HEAD"]);
        (base, candidate)
    }

    struct Fixture {
        _temporary: TempDir,
        remote: Arc<Mutex<Vec<Value>>>,
        reviews: Arc<Mutex<Vec<Value>>>,
        checks: Arc<Mutex<Vec<Value>>>,
        fail_reviews: Arc<AtomicBool>,
        creates: Arc<AtomicUsize>,
        merges: Arc<Mutex<Vec<Value>>>,
        runtime: DeliveryRuntime,
        task_id: i64,
        candidate: String,
        remote_path: PathBuf,
        server: tokio::task::JoinHandle<()>,
    }

    impl Fixture {
        async fn new(merge: bool) -> Self {
            let temporary = TempDir::new().expect("temp");
            let repository_path = temporary.path().join("repository");
            let (base, candidate) = init_repository(&repository_path);
            let common_dir = std::fs::canonicalize(repository_path.join(".git"))
                .expect("common dir")
                .to_str()
                .expect("utf8")
                .to_owned();

            let state_dir = temporary.path().join("state");
            std::fs::create_dir_all(&state_dir).expect("state");
            let namespace = crate::git::state_namespace(&state_dir).expect("namespace");
            let mut connection = store::open(&state_dir).expect("database");
            let repository = register_repository(&mut connection, &common_dir).expect("repository");
            store::set_repository_configuration(
                &mut connection,
                repository.id,
                &store::RepositoryConfiguration {
                    image: "image".to_owned(),
                    max_duration_seconds: 60,
                    project_check: store::ProjectCheck {
                        command: "true".to_owned(),
                        timeout_ms: 1000,
                    },
                    acceptance_checks: Vec::new(),
                },
            )
            .expect("configuration");
            store::set_delivery_settings(
                &mut connection,
                repository.id,
                &DeliverySettings {
                    owner: "o".to_owned(),
                    name: "r".to_owned(),
                    base_branch: "main".to_owned(),
                    trusted_reviewers: vec!["compte-rendu".to_owned()],
                    checks: vec!["compte-rendu".to_owned()],
                },
            )
            .expect("settings");
            assert_eq!(base.len(), 40);
            let task = admit_task(
                &mut connection,
                repository.id,
                &base,
                Vec::new(),
                TaskAuthorization { merge },
            )
            .expect("task");
            let job = start_code_job(&mut connection, repository.id, task.id, &base, &namespace)
                .expect("job");
            record_code_job_candidate(&mut connection, job.id, &candidate).expect("candidate");
            finish_code_job(
                &mut connection,
                job.id,
                CodeJobStatus::Succeeded,
                Some(&candidate),
                &[],
                None,
                false,
            )
            .expect("finish");

            let remote_path = temporary.path().join("remote");
            std::fs::create_dir_all(remote_path.join("o")).expect("remote");
            let bare = remote_path.join("o/r.git");
            std::fs::create_dir_all(&bare).expect("bare");
            git(&bare, &["init", "-q", "--bare"]);

            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let address = listener.local_addr().expect("address");
            let base_url = format!("http://{address}");
            let fake = FakeGitHub {
                base: Arc::new(Mutex::new(base_url.clone())),
                head_sha: Arc::new(Mutex::new(candidate.clone())),
                pulls: Arc::new(Mutex::new(Vec::new())),
                reviews: Arc::new(Mutex::new(Vec::new())),
                checks: Arc::new(Mutex::new(Vec::new())),
                fail_reviews: Arc::new(AtomicBool::new(false)),
                creates: Arc::new(AtomicUsize::new(0)),
                merges: Arc::new(Mutex::new(Vec::new())),
            };
            let router = Router::new()
                .route("/repos/o/r/pulls", get(list_pulls).post(create_pull))
                .route("/repos/o/r/pulls/1", get(get_pull))
                .route("/repos/o/r/pulls/1/reviews", get(list_reviews))
                .route("/repos/o/r/commits/{sha}/check-runs", get(list_checks))
                .route("/repos/o/r/pulls/1/merge", put(merge_pull))
                .with_state(fake.clone());
            let server = tokio::spawn(async move {
                axum::serve(listener, router).await.expect("stub server");
            });

            let engine = Arc::new(
                Engine::new(
                    state_dir,
                    Arc::new(Mutex::new(connection)),
                    "msb".to_owned(),
                )
                .expect("engine"),
            );
            let client = GitHubClient::new(base_url, "test-token".to_owned()).expect("client");
            let runtime = DeliveryRuntime::with_client(
                engine,
                client,
                remote_path.to_str().expect("utf8").to_owned(),
            );
            Self {
                _temporary: temporary,
                remote: fake.pulls,
                reviews: fake.reviews,
                checks: fake.checks,
                fail_reviews: fake.fail_reviews,
                creates: fake.creates,
                merges: fake.merges,
                runtime,
                task_id: task.id,
                candidate,
                remote_path: bare,
                server,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[tokio::test]
    async fn awaiting_delivery_blocks_engine_prepare_for_another_task() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let first = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("first task");
        assert!(first.delivery_pending);
        let second = fixture
            .runtime
            .engine
            .with(|connection| {
                admit_task(
                    connection,
                    first.repository_id,
                    &first.base_sha,
                    Vec::new(),
                    TaskAuthorization { merge: false },
                )
            })
            .expect("second task");
        let error = match fixture.runtime.engine.prepare(second.id).await {
            Ok(_) => panic!("a pending delivery Task must hold the repository"),
            Err(error) => error,
        };
        assert!(matches!(error, crate::error::Error::Conflict(_)));
        assert!(error.to_string().contains("active delivery Task"));
    }

    #[tokio::test]
    async fn observes_a_pending_review_until_it_is_submitted() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        *fixture.reviews.lock().expect("reviews") = vec![json!({
            "id": 1,
            "commit_id": fixture.candidate,
            "state": "PENDING",
            "body": null,
            "user": { "login": "compte-rendu" },
        })];
        *fixture.checks.lock().expect("checks") = vec![json!({
            "id": 10,
            "name": "compte-rendu",
            "status": "completed",
            "conclusion": "success",
        })];

        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe pending");
        let decision = fixture.decision();
        assert_eq!(decision, crate::reconcile::Decision::Idle);

        *fixture.reviews.lock().expect("reviews") = vec![json!({
            "id": 1,
            "commit_id": fixture.candidate,
            "state": "APPROVED",
            "body": "cleared",
            "user": { "login": "compte-rendu" },
        })];
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe approved");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::FinishReviewedPr {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
            }
        );
    }

    impl Fixture {
        fn approve(&self) {
            *self.reviews.lock().expect("reviews") = vec![json!({
                "id": 1,
                "commit_id": self.candidate,
                "state": "APPROVED",
                "body": "cleared",
                "user": { "login": "compte-rendu" },
            })];
            *self.checks.lock().expect("checks") = vec![json!({
                "id": 10,
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success",
            })];
        }

        fn decision(&self) -> crate::reconcile::Decision {
            let snapshot = self
                .runtime
                .engine
                .with(|connection| store::reconciliation_snapshots(connection))
                .expect("snapshots")
                .into_iter()
                .find(|snapshot| snapshot.repository_id == 1)
                .expect("repository snapshot");
            crate::reconcile::decide(&snapshot)
        }
    }

    #[tokio::test]
    async fn publish_reuses_the_open_pull_request_on_retry() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("first publish");
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("retry publish");
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.remote.lock().expect("pulls").len(), 1);
        let branch = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task")
            .branch
            .expect("branch");
        assert!(branch.starts_with("usine/"));
        assert!(branch.ends_with(&format!("/task-{}", fixture.task_id)));
        assert_eq!(
            branch,
            crate::store::task_branch(fixture.runtime.engine.namespace(), fixture.task_id)
        );
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            fixture.candidate
        );
    }

    #[tokio::test]
    async fn merge_sends_the_expected_sha_and_finishes_merged() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("merge");
        let merges = fixture.merges.lock().expect("merges");
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0]["sha"], fixture.candidate);
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn reviewed_pr_requires_a_matching_live_head() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture
            .runtime
            .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("reviewed");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn stale_approval_cannot_release_reviewed_pr() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe approved");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::FinishReviewedPr {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
            }
        );

        *fixture.reviews.lock().expect("reviews") = vec![
            json!({
                "id": 1,
                "commit_id": fixture.candidate,
                "state": "APPROVED",
                "body": "cleared",
                "user": { "login": "compte-rendu" },
            }),
            json!({
                "id": 2,
                "commit_id": fixture.candidate,
                "state": "DISMISSED",
                "body": "dismissed",
                "user": { "login": "compte-rendu" },
            }),
        ];
        *fixture.checks.lock().expect("checks") = vec![
            json!({
                "id": 10,
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success",
            }),
            json!({
                "id": 11,
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "failure",
            }),
        ];
        let error = fixture
            .runtime
            .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect_err("stale approval must not release");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
    }

    #[tokio::test]
    async fn stale_observations_block_merge() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe approved");
        *fixture.checks.lock().expect("checks") = vec![json!({
            "id": 11,
            "name": "compte-rendu",
            "status": "completed",
            "conclusion": "failure",
        })];
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("re-run failure must block merge");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        assert!(fixture.merges.lock().expect("merges").is_empty());
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
    }

    #[tokio::test]
    async fn incomplete_refresh_blocks_terminal_action() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.fail_reviews.store(true, Ordering::SeqCst);
        let error = fixture
            .runtime
            .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect_err("incomplete refresh must fail closed");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
    }

    #[tokio::test]
    async fn pending_delivery_keeps_its_bound_repository_after_configuration_update() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::set_delivery_settings(
                    connection,
                    1,
                    &DeliverySettings {
                        owner: "other".to_owned(),
                        name: "other".to_owned(),
                        base_branch: "release".to_owned(),
                        trusted_reviewers: vec!["someone-else".to_owned()],
                        checks: vec!["other".to_owned()],
                    },
                )
            })
            .expect("update settings");
        fixture.approve();
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("bound repository merge");
        assert_eq!(fixture.merges.lock().expect("merges").len(), 1);
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn confirms_an_exact_pull_request_merged_before_restart() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
        }
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm merged");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn closed_unmerged_pull_request_fails_closed() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(false);
        }
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect_err("closed unmerged must fail");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn live_head_divergence_fails_closed_before_merge() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["head"]["sha"] = json!("3333333333333333333333333333333333333333");
        }
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("head mismatch");
        assert!(fixture.merges.lock().expect("merges").is_empty());
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
    }

    #[tokio::test]
    async fn live_base_branch_mismatch_fails_closed() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["base"]["ref"] = json!("release");
        }
        let error = fixture
            .runtime
            .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect_err("base mismatch");
        assert!(error.to_string().contains("base"));
    }
}
