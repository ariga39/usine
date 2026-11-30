use std::sync::Arc;

use crate::codejob::{Engine, RunControl};
use crate::error::{Error, Result};
use crate::git;
use crate::github::{GitHubClient, PullRequestObservation};
use crate::store::{
    self, CodeJobStatus, DeliveryJobKind, DeliveryObservation, DeliverySettings, PullRequestFact,
    ReviewFact, Task, TaskStatus, task_branch,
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
        let push_base = std::env::var("USINE_GITHUB_PUSH_BASE")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "https://github.com".to_owned());
        Ok(Self {
            engine,
            client: GitHubClient::from_environment()?,
            push_base,
        })
    }

    pub fn with_client(engine: Arc<Engine>, client: GitHubClient, push_base: String) -> Self {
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
        let branch = task_branch(task.id);
        let pushed = git::push_candidate(
            common_dir,
            &self.remote_url(settings),
            expected_sha,
            &branch,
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
                &branch,
                &settings.base_branch,
            )
            .await?
        {
            Some(pull) => pull,
            None => {
                client
                    .create_pull_request(
                        &settings.owner,
                        &settings.name,
                        &branch,
                        &settings.base_branch,
                        &format!("Usine task {}", task.id),
                    )
                    .await?
            }
        };
        self.record_pull_request(task.id, pull)
    }

    /// Finish as `reviewed_pr` after re-verifying the exact live PR.
    pub async fn finish_reviewed(
        &self,
        task_id: i64,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        let (task, _common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let client = self.client()?;
        let number = task
            .pr_number
            .ok_or_else(|| Error::internal(format!("task {task_id} has no pull request")))?;
        let pull = client
            .get_pull_request(&settings.owner, &settings.name, number)
            .await?;
        verify_live_pull(
            &pull,
            expected_sha,
            &settings.base_branch,
            &task_branch(task_id),
        )?;
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        self.engine
            .with(|connection| store::mark_task_reviewed_pr(connection, task_id))?;
        self.record_pull_request(task_id, pull)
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
            .merge_inner(&task, &settings, expected_sha, pr_number, control)
            .await;
        match result {
            Ok(()) => {
                self.engine.with(|connection| {
                    store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
                })?;
                self.engine
                    .with(|connection| store::mark_task_merged(connection, task_id))?;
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
                }
                Err(error)
            }
        }
    }

    async fn merge_inner(
        &self,
        task: &Task,
        settings: &DeliverySettings,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
    ) -> Result<()> {
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        let client = self.client()?;
        let pull = client
            .get_pull_request(&settings.owner, &settings.name, pr_number)
            .await?;
        verify_live_pull(
            &pull,
            expected_sha,
            &settings.base_branch,
            &task_branch(task.id),
        )?;
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        client
            .merge_pull_request(&settings.owner, &settings.name, pr_number, expected_sha)
            .await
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
        self.record_pull_request(observation.task_id, pull)?;

        let reviews = client
            .list_reviews(
                &observation.settings.owner,
                &observation.settings.name,
                observation.pr_number,
            )
            .await?;
        for review in reviews {
            self.engine.with(|connection| {
                store::upsert_review(
                    connection,
                    observation.task_id,
                    &ReviewFact {
                        review_id: review.id,
                        sha: review.sha,
                        state: review.state,
                        author: review.author,
                        body: truncate(review.body),
                    },
                )
            })?;
        }

        let runs = client
            .list_check_runs(
                &observation.settings.owner,
                &observation.settings.name,
                &head_sha,
            )
            .await?;
        for name in &observation.settings.checks {
            let Some(run) = runs
                .iter()
                .filter(|run| run.name == *name)
                .max_by_key(|run| run.id)
            else {
                continue;
            };
            self.engine.with(|connection| {
                store::upsert_check(
                    connection,
                    observation.task_id,
                    &store::CheckFact {
                        sha: head_sha.clone(),
                        name: run.name.clone(),
                        run_id: run.id,
                        status: run.status.clone(),
                        conclusion: run.conclusion.clone(),
                    },
                )
            })?;
        }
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
        if task.status != TaskStatus::Checked {
            return Err(Error::conflict(format!(
                "task {task_id} is {} and cannot start delivery",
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
        let settings = self
            .engine
            .with(|connection| store::get_delivery_settings(connection, task.repository_id))?
            .ok_or_else(|| {
                Error::invalid(format!(
                    "repository {} has no delivery settings",
                    task.repository_id
                ))
            })?;
        Ok((task, repository.common_dir, settings))
    }
}

fn verify_live_pull(
    pull: &PullRequestObservation,
    expected_sha: &str,
    base_branch: &str,
    branch: &str,
) -> Result<()> {
    if pull.state != "open" {
        return Err(Error::conflict(format!(
            "pull request #{} is {} and cannot finish delivery",
            pull.number, pull.state
        )));
    }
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
