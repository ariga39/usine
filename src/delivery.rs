use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::codejob::{Engine, RunControl};
use crate::error::{Error, Result};
use crate::git;
use crate::github::{GitHubClient, PullRequestObservation};
use crate::reconcile::{self, Decision, SelectedCheckOutcome};
use crate::store::{
    self, CheckEvidence, CheckFact, CheckStatus, CodeJobStatus, DeliveryJobKind,
    DeliveryObservation, DeliverySettings, DeliveryTaskSnapshot, PullRequestFact,
    ReviewCommentFact, ReviewFact, Task, TaskDecision, TaskStatus,
};

const MAX_FAILURE_LENGTH: usize = 8192;
const WAKE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_WAKE_DIAGNOSTIC_BYTES: usize = 8192;
const GITHUB_BASE: &str = "https://github.com";

/// Whether one reconcile pass delivered an orchestrator wakeup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotifyOutcome {
    /// The configured wake command completed successfully.
    Delivered,
    /// No command ran because an attempt is running, already succeeded, or is
    /// waiting for its durable retry backoff.
    Skipped,
}

/// Whether a merge completed or the candidate needs synchronization.
#[derive(Debug)]
pub enum MergeOutcome {
    Merged,
    SyncRequired(String),
}

enum RefreshPurpose {
    DeliveryGate,
    ManualMerge,
    Observation,
}

type RefreshedDelivery = (PullRequestObservation, Vec<ReviewFact>, Vec<CheckFact>);

#[derive(Debug, Serialize)]
pub(crate) struct TaskObservation {
    pub task: Task,
    pub pr: Option<PullRequestFact>,
    pub checks: Vec<CheckFact>,
    pub check_outcome: Option<SelectedCheckOutcome>,
    pub reviews: Vec<ReviewFact>,
    pub review_comments: Vec<ReviewCommentFact>,
    pub verdict: Decision,
    pub timed_out: bool,
}

impl TaskObservation {
    pub(crate) fn actionable(&self) -> bool {
        self.verdict != Decision::Idle
            || self.task.status.is_terminal()
            || (self.task.status == TaskStatus::Checked && !self.task.delivery_pending)
    }
}

/// Canonical host URL for a repository's GitHub delivery target.
pub(crate) fn github_remote_url(settings: &DeliverySettings) -> String {
    format!("{GITHUB_BASE}/{}/{}.git", settings.owner, settings.name)
}

/// Host delivery token, held only in daemon memory for Git and REST calls.
pub(crate) fn github_token() -> Option<String> {
    std::env::var("USINE_GITHUB_TOKEN")
        .ok()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
}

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
            push_base: GITHUB_BASE.to_owned(),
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
            push_base: GITHUB_BASE.to_owned(),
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
        github_token()
    }

    /// Push the exact candidate without force and create or reuse its pull request.
    pub async fn publish(
        &self,
        task_id: i64,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        let (task, common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let verified = self
            .engine
            .with(|connection| store::verified_code_job(connection, task_id, Some(expected_sha)))?
            .ok_or_else(|| Error::conflict(format!("task {task_id} has no verified candidate")))?;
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
            .publish_inner(&task, &common_dir, &settings, &verified.checks, control)
            .await;
        match result {
            Ok(()) => {
                self.engine.with(|connection| {
                    store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
                })?;
                Ok(())
            }
            Err(error) => {
                let retry = error.is_transient()
                    && !control.cancel.is_cancelled()
                    && !control.shutdown.is_cancelled();
                let (status, record_failure) = if retry {
                    // The attempt failed without a permanent refusal. Keep the
                    // Task checked and delivery-pending so reconciliation can
                    // push the same branch and reuse its pull request again.
                    (CodeJobStatus::Failed, true)
                } else {
                    stop_status(control)
                };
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
                if status == CodeJobStatus::Failed && !retry {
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
        checks: &[CheckEvidence],
        control: &RunControl,
    ) -> Result<()> {
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {} has no stable branch", task.id)))?;
        let expected_sha = task
            .candidate_sha
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {} has no candidate", task.id)))?;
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
            Some(pull) => {
                if task.pr_number.is_some_and(|number| pull.number != number) {
                    return Err(Error::conflict(format!(
                        "pull request #{} does not match the original pull request for task {}",
                        pull.number, task.id
                    )));
                }
                if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
                    return Err(interrupted_error(control));
                }
                pull
            }
            None if task.pr_number.is_some() => {
                return Err(Error::conflict(format!(
                    "task {} no longer has its original open pull request on {branch}",
                    task.id
                )));
            }
            None => {
                let title = pull_request_title(task, common_dir).await?;
                let body = pull_request_body(task, checks);
                if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
                    return Err(interrupted_error(control));
                }
                let abandoned = self
                    .engine
                    .with(|connection| store::task_in_abandoned_campaign(connection, task.id))?;
                if abandoned {
                    return Err(Error::conflict(format!(
                        "task {} was abandoned before publication",
                        task.id
                    )));
                }
                match client
                    .create_pull_request(
                        &settings.owner,
                        &settings.name,
                        branch,
                        &settings.base_branch,
                        &title,
                        &body,
                    )
                    .await
                {
                    Ok(pull) => pull,
                    Err(error) => {
                        // Creation can race with another publisher after the lookup.
                        client
                            .find_open_pull_request(
                                &settings.owner,
                                &settings.name,
                                branch,
                                &settings.base_branch,
                            )
                            .await?
                            .ok_or(error)?
                    }
                }
            }
        };
        if task.pr_number.is_some() && task.published_sha.as_deref() != Some(expected_sha) {
            let mut comment = format!("Usine republished frozen SHA `{expected_sha}`.\n\n");
            append_local_verification(&mut comment, checks);
            client
                .post_issue_comment(&settings.owner, &settings.name, pull.number, &comment)
                .await?;
        }
        // The successful non-force push moved the task branch to the expected
        // commit, so the same open pull request now heads that exact commit.
        // Persist the publication and its bound PR facts together so a crash
        // leaves either the complete old state or the complete new state.
        let mut pull = pull;
        pull.head_sha = expected_sha.to_owned();
        // Mergeability described the previous head. The next observation must
        // recompute it for the pushed candidate instead of leaving a stale
        // conflict that would start another synchronization.
        pull.mergeable_state = None;
        self.engine.with(|connection| {
            store::record_published_pull_request(
                connection,
                task.id,
                expected_sha,
                &pull_fact(&pull),
            )
        })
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
        let refreshed = self
            .refresh(&task, &settings, RefreshPurpose::DeliveryGate)
            .await?;
        self.require_refreshed_decision(&task, &settings, &refreshed, &expected, false)?;
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {task_id} has no stable branch")))?;
        verify_open_pull(&refreshed.0, expected_sha, &settings.base_branch, branch)?;
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        self.engine
            .with(|connection| store::mark_task_reviewed_pr(connection, task_id))?;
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
        let refreshed = self
            .refresh(&task, &settings, RefreshPurpose::DeliveryGate)
            .await?;
        self.require_refreshed_decision(&task, &settings, &refreshed, &expected, false)?;
        let (pull, _, _) = refreshed;
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {task_id} has no stable branch")))?;
        verify_merged_pull(&pull, expected_sha, &settings.base_branch, branch)?;
        let Some(merge_commit_sha) = integrated_merge_commit(&pull) else {
            return Err(Error::busy(format!(
                "pull request #{} merged without an integrated commit; still observing",
                pull.number
            )));
        };
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        self.engine.with(|connection| {
            store::mark_task_merged(connection, task_id, Some(merge_commit_sha))
        })?;
        self.engine
            .with(|connection| store::clear_task_dispatches(connection, task_id))?;
        Ok(())
    }

    /// Merge with the expected SHA and respect GitHub repository rulesets.
    pub async fn merge(
        &self,
        task_id: i64,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
    ) -> Result<MergeOutcome> {
        self.merge_with_refresh(
            task_id,
            expected_sha,
            pr_number,
            control,
            RefreshPurpose::DeliveryGate,
        )
        .await
    }

    pub(crate) async fn merge_manual(
        &self,
        task_id: i64,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
    ) -> Result<MergeOutcome> {
        self.merge_with_refresh(
            task_id,
            expected_sha,
            pr_number,
            control,
            RefreshPurpose::ManualMerge,
        )
        .await
    }

    async fn merge_with_refresh(
        &self,
        task_id: i64,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
        purpose: RefreshPurpose,
    ) -> Result<MergeOutcome> {
        let (task, _common_dir, settings) = self.delivery_context(task_id, expected_sha)?;
        let expected = Decision::StartMergeJob {
            task_id,
            expected_sha: expected_sha.to_owned(),
            pr_number,
        };
        let manual_merge = matches!(purpose, RefreshPurpose::ManualMerge);
        let refreshed = self.refresh(&task, &settings, purpose).await?;
        self.require_refreshed_decision(&task, &settings, &refreshed, &expected, manual_merge)?;
        let (pull, _, _) = refreshed;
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
            .merge_inner(job.id, &settings, expected_sha, pr_number, control)
            .await;
        match result {
            Ok(merge_commit_sha) => {
                self.engine.with(|connection| {
                    store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
                })?;
                self.engine.with(|connection| {
                    store::mark_task_merged(connection, task_id, Some(&merge_commit_sha))
                })?;
                self.engine
                    .with(|connection| store::clear_task_dispatches(connection, task_id))?;
                Ok(MergeOutcome::Merged)
            }
            Err(Error::Ambiguous(_)) => self
                .resolve_merge_outcome(&task, &settings, expected_sha, pr_number, job.id)
                .await
                .map(|()| MergeOutcome::Merged),
            Err(Error::Conflict(failure)) if merge_needs_sync(&pull, &failure) => {
                // GitHub rejected the merge because the base moved or the head
                // conflicts. That is a recoverable synchronization event, not
                // a Task failure: record the exact pair, release the merge job,
                // and let reconciliation start the one sync CodeJob for it.
                self.engine.with(|connection| {
                    store::settle_merge_sync_request(
                        connection,
                        job.id,
                        &truncate(failure.clone()),
                        &pull.base_sha,
                    )
                })?;
                Ok(MergeOutcome::SyncRequired(failure))
            }
            Err(error) => {
                let dispatched = self
                    .engine
                    .with(|connection| store::delivery_merge_dispatched(connection, task_id))?;
                let status = if dispatched {
                    // A dispatched merge only returns here on a known
                    // non-ambiguous GitHub failure, even if abandonment asked
                    // us to cancel while that response was in flight.
                    CodeJobStatus::Failed
                } else if control.shutdown.is_cancelled() {
                    CodeJobStatus::Interrupted
                } else if control.cancel.is_cancelled() {
                    CodeJobStatus::Cancelled
                } else {
                    CodeJobStatus::Failed
                };
                let failure = truncate(error.to_string());
                if status == CodeJobStatus::Failed {
                    // The known rejection, its cleared dispatch, and the Task
                    // failure are one durable transition.
                    self.engine.with(|connection| {
                        store::settle_merge_failure(connection, job.id, &failure)
                    })?;
                } else {
                    self.engine.with(|connection| {
                        store::finish_delivery_job(connection, job.id, status, None)
                    })?;
                }
                Err(error)
            }
        }
    }

    async fn merge_inner(
        &self,
        job_id: i64,
        settings: &DeliverySettings,
        expected_sha: &str,
        pr_number: i64,
        control: &RunControl,
    ) -> Result<String> {
        if control.cancel.is_cancelled() || control.shutdown.is_cancelled() {
            return Err(interrupted_error(control));
        }
        let client = self.client()?;
        self.engine
            .with(|connection| store::dispatch_delivery_job(connection, job_id))?;
        client
            .merge_pull_request(
                &settings.owner,
                &settings.name,
                pr_number,
                expected_sha,
                settings.merge_method,
            )
            .await
    }

    /// Resolve an ambiguous merge response without claiming an unknown outcome.
    async fn resolve_merge_outcome(
        &self,
        task: &Task,
        settings: &DeliverySettings,
        expected_sha: &str,
        pr_number: i64,
        job_id: i64,
    ) -> Result<()> {
        let client = self.client()?;
        let pull = match client
            .get_pull_request(&settings.owner, &settings.name, pr_number)
            .await
        {
            Ok(pull) => pull,
            Err(error) => {
                self.engine.with(|connection| {
                    store::finish_delivery_job(
                        connection,
                        job_id,
                        CodeJobStatus::Interrupted,
                        Some(&truncate(error.to_string())),
                    )
                })?;
                return Err(Error::busy(format!(
                    "merge outcome for task {} is still unknown: {error}",
                    task.id
                )));
            }
        };
        self.record_pull_request(task.id, pull.clone())?;
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {} has no stable branch", task.id)))?;
        if pull.merged {
            match verify_merged_pull(&pull, expected_sha, &settings.base_branch, branch) {
                Ok(()) => {
                    let Some(merge_commit_sha) = integrated_merge_commit(&pull) else {
                        self.engine.with(|connection| {
                            store::finish_delivery_job(
                                connection,
                                job_id,
                                CodeJobStatus::Interrupted,
                                Some("merge outcome has no integrated commit"),
                            )
                        })?;
                        return Err(Error::busy(format!(
                            "merge outcome for task {} has no integrated commit yet",
                            task.id
                        )));
                    };
                    self.engine.with(|connection| {
                        store::finish_delivery_job(
                            connection,
                            job_id,
                            CodeJobStatus::Succeeded,
                            None,
                        )
                    })?;
                    self.engine.with(|connection| {
                        store::mark_task_merged(connection, task.id, Some(merge_commit_sha))
                    })?;
                    self.engine
                        .with(|connection| store::clear_task_dispatches(connection, task.id))?;
                    Ok(())
                }
                Err(error) => {
                    let failure = truncate(error.to_string());
                    self.engine.with(|connection| {
                        store::settle_merge_failure(connection, job_id, &failure)
                    })?;
                    Err(error)
                }
            }
        } else if pull.state == "closed" {
            let failure = format!("pull request #{pr_number} closed without the expected merge");
            self.engine
                .with(|connection| store::settle_merge_failure(connection, job_id, &failure))?;
            Err(Error::conflict(failure))
        } else {
            self.engine.with(|connection| {
                store::finish_delivery_job(
                    connection,
                    job_id,
                    CodeJobStatus::Interrupted,
                    Some("merge outcome was not observed"),
                )
            })?;
            Err(Error::busy(format!(
                "merge outcome for task {} was not observed",
                task.id
            )))
        }
    }

    /// Fetch the complete current PR, reviews, and selected checks into SQLite.
    async fn refresh(
        &self,
        task: &Task,
        settings: &DeliverySettings,
        purpose: RefreshPurpose,
    ) -> Result<RefreshedDelivery> {
        let client = self.client()?;
        let number = task
            .pr_number
            .ok_or_else(|| Error::internal(format!("task {} has no pull request", task.id)))?;
        let read_error = |fact, error| match purpose {
            RefreshPurpose::DeliveryGate => {
                Error::busy(format!("cannot refresh task {} {fact}: {error}", task.id))
            }
            RefreshPurpose::ManualMerge | RefreshPurpose::Observation => error,
        };
        let pull = client
            .get_pull_request(&settings.owner, &settings.name, number)
            .await
            .map_err(|error| read_error("pull request", error))?;
        let reviews = client
            .list_reviews(&settings.owner, &settings.name, number)
            .await
            .map_err(|error| read_error("reviews", error))?;
        let comments = client
            .list_review_comments(&settings.owner, &settings.name, number)
            .await
            .map_err(|error| read_error("review comments", error))?;
        let runs = client
            .list_check_runs(&settings.owner, &settings.name, &pull.head_sha)
            .await
            .map_err(|error| read_error("checks", error))?;
        let reviews = reviews
            .into_iter()
            .map(|review| ReviewFact {
                review_id: review.id,
                sha: review.sha,
                state: review.state,
                author: review.author,
                body: truncate(review.body),
                submitted_at: review.submitted_at,
            })
            .collect::<Vec<_>>();
        let comments = review_comments(comments);
        let checks = selected_checks(settings, &pull.head_sha, &runs);
        let recorded = self.engine.with(|connection| {
            store::record_observation(
                connection,
                task.id,
                task.published_sha.as_deref(),
                &pull.head_sha,
                &reviews,
                &comments,
                &checks,
                &pull_fact(&pull),
            )
        })?;
        if !recorded {
            return Err(Error::busy(format!(
                "delivery facts changed for task {}",
                task.id
            )));
        }
        Ok((pull, reviews, checks))
    }

    fn require_refreshed_decision(
        &self,
        task: &Task,
        settings: &DeliverySettings,
        refreshed: &RefreshedDelivery,
        expected: &Decision,
        manual_merge: bool,
    ) -> Result<()> {
        let (pull, reviews, checks) = refreshed;
        let (decisions, notifications) = self
            .engine
            .with(|connection| store::delivery_control_facts(connection, task.id))?;
        let (campaign_abandoned, merge_dispatched) = self.engine.with(|connection| {
            Ok((
                store::task_in_abandoned_campaign(connection, task.id)?,
                store::delivery_merge_dispatched(connection, task.id)?,
            ))
        })?;
        let mut snapshot = self
            .engine
            .with(|connection| store::load_delivery_task(connection, task.clone()))?;
        snapshot.campaign_abandoned = campaign_abandoned;
        snapshot.merge_dispatched = merge_dispatched;
        snapshot.pr = Some(pull_fact(pull));
        snapshot.reviews = reviews.to_vec();
        snapshot.review_comments = Vec::new();
        snapshot.checks = checks.to_vec();
        snapshot.decisions = decisions;
        snapshot.notifications = notifications;
        let decision = reconcile::decide_delivery(settings, &snapshot);
        if &decision == expected {
            return Ok(());
        }
        if let Decision::FailTask { failure, .. } = decision {
            self.engine
                .with(|connection| store::fail_delivery_task(connection, task.id, &failure))?;
            return Err(Error::conflict(failure));
        }
        if let (true, Decision::StartMergeJob { expected_sha, .. }) = (manual_merge, expected) {
            return Err(explain_merge_refusal(
                settings,
                &snapshot,
                expected_sha,
                &decision,
            ));
        }
        if matches!(decision, Decision::StartSyncCodeJob { .. }) {
            return Err(Error::busy(format!(
                "task {} candidate requires synchronization before merge",
                task.id
            )));
        }
        Err(Error::busy(format!(
            "current delivery evidence does not permit the requested action for task {}",
            task.id
        )))
    }

    /// Resolve interrupted MergeJobs whose GitHub outcome was never observed.
    ///
    /// A sync GitHub merge has no request identifier, so an open pull request
    /// is not evidence that the request will never land. Its head can move
    /// away and return to the dispatched SHA, so only a final merged or closed
    /// observation settles the claim. The same observation resumes on every
    /// restart and never repeats a merge.
    pub async fn recover_interrupted_jobs(&self, observe_merges: bool) -> Result<()> {
        self.engine
            .with(store::mark_running_delivery_jobs_interrupted)?;
        self.engine
            .with(store::mark_running_notify_jobs_interrupted)?;
        // A previous daemon may have settled a known merge rejection but
        // crashed before failing its Task. Only a rejection for the current
        // candidate can settle the Task; an older job retires by itself.
        let failures = self
            .engine
            .with(|connection| store::failed_merge_jobs_awaiting_task_settlement(connection))?;
        for job in failures {
            let failure = job
                .failure
                .as_deref()
                .unwrap_or("dispatched merge was rejected");
            self.engine
                .with(|connection| store::settle_merge_failure(connection, job.id, failure))?;
        }
        if observe_merges {
            self.observe_uncertain_merges(true).await?;
        }
        Ok(())
    }

    /// Observe every dispatched merge whose response was never received.
    ///
    /// `settle_observed_merges` is false during ordinary polling so an exact
    /// merge still reaches `ConfirmMerged` through the normal observation
    /// path. Definite merged or closed outcomes are settled either way.
    async fn observe_uncertain_merges(&self, settle_observed_merges: bool) -> Result<()> {
        let Some(client) = self.client.as_ref() else {
            return Ok(());
        };
        let jobs = self
            .engine
            .with(|connection| store::uncertain_merge_jobs(connection))?;
        for job in jobs {
            if let Err(error) = self
                .resolve_uncertain_merge(client, &job, settle_observed_merges, None)
                .await
            {
                eprintln!(
                    "usine: merge outcome for task {} remains unknown: {error}",
                    job.task_id
                );
            }
        }
        Ok(())
    }

    async fn resolve_uncertain_merge(
        &self,
        client: &GitHubClient,
        job: &crate::store::DeliveryJob,
        settle_observed_merges: bool,
        observed: Option<&PullRequestObservation>,
    ) -> Result<()> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, job.task_id))?;
        let current = self
            .engine
            .with(|connection| store::merge_job_is_current(connection, job))?;
        if task.status == TaskStatus::Merged {
            if current {
                if job.status == CodeJobStatus::Interrupted {
                    self.engine.with(|connection| {
                        store::settle_interrupted_merge(
                            connection,
                            job.id,
                            CodeJobStatus::Succeeded,
                            None,
                        )
                    })?;
                }
                self.engine
                    .with(|connection| store::clear_task_dispatches(connection, task.id))?;
            } else if job.status == CodeJobStatus::Succeeded {
                self.engine
                    .with(|connection| store::clear_delivery_job_dispatch(connection, job.id))?;
            } else {
                let failure = format!(
                    "merge job {} was superseded by a newer Task outcome",
                    job.id
                );
                self.engine
                    .with(|connection| store::settle_merge_failure(connection, job.id, &failure))?;
            }
            return Ok(());
        }
        if !matches!(
            task.status,
            TaskStatus::Checked
                | TaskStatus::AwaitingDecision
                | TaskStatus::Cancelled
                | TaskStatus::ReviewedPr
        ) {
            return Ok(());
        }
        let Some(settings) = task.delivery.clone() else {
            return Ok(());
        };
        let Some(pr_number) = job.pr_number else {
            return Ok(());
        };
        let Some(branch) = task.branch.as_deref() else {
            return Ok(());
        };
        let pull = match observed.filter(|pull| pull.number == pr_number) {
            Some(pull) => pull.clone(),
            None => {
                client
                    .get_pull_request(&settings.owner, &settings.name, pr_number)
                    .await?
            }
        };
        if task.pr_number.is_none() || task.pr_number == Some(pr_number) {
            self.record_pull_request(task.id, pull.clone())?;
        }
        if current {
            if pull.merged {
                match verify_merged_pull(&pull, &job.expected_sha, &settings.base_branch, branch) {
                    Ok(()) => {
                        if !settle_observed_merges
                            && matches!(
                                task.status,
                                TaskStatus::Checked
                                    | TaskStatus::AwaitingDecision
                                    | TaskStatus::ReviewedPr
                            )
                        {
                            // The ordinary observation path records this exact
                            // merge and requests ConfirmMerged itself.
                            return Ok(());
                        }
                        let Some(merge_commit_sha) = integrated_merge_commit(&pull) else {
                            // A later observation may still supply the
                            // integrated commit. Keep the dispatch unresolved.
                            return Ok(());
                        };
                        if job.status == CodeJobStatus::Interrupted {
                            self.engine.with(|connection| {
                                store::settle_interrupted_merge(
                                    connection,
                                    job.id,
                                    CodeJobStatus::Succeeded,
                                    None,
                                )
                            })?;
                        }
                        self.engine.with(|connection| {
                            store::mark_task_merged(connection, task.id, Some(merge_commit_sha))
                        })?;
                        self.engine
                            .with(|connection| store::clear_task_dispatches(connection, task.id))?;
                    }
                    Err(error) => {
                        let failure = truncate(error.to_string());
                        self.settle_merge_observation_failure(job, &failure)?;
                    }
                }
            } else if pull.state == "closed" {
                let failure =
                    format!("pull request #{pr_number} closed without the expected merge");
                self.settle_merge_observation_failure(job, &failure)?;
            }
            // An open pull request may return to the dispatched head, so a
            // temporary mismatch cannot revoke the outstanding request. Keep
            // the claim and never repeat the merge on this uncertainty.
        } else if job.status == CodeJobStatus::Succeeded {
            // The successful response is already durable; only its Task
            // settlement was lost by the restart. It belongs to an older
            // attempt, so release its dispatch without speaking for the Task.
            self.engine
                .with(|connection| store::clear_delivery_job_dispatch(connection, job.id))?;
        } else if pull.merged
            && verify_merged_pull(&pull, &job.expected_sha, &settings.base_branch, branch).is_ok()
        {
            self.engine.with(|connection| {
                store::settle_interrupted_merge(connection, job.id, CodeJobStatus::Succeeded, None)
            })?;
            self.engine
                .with(|connection| store::clear_delivery_job_dispatch(connection, job.id))?;
        } else if pull.state == "closed" {
            let failure = format!("merge job {} for an older candidate was superseded", job.id);
            self.engine
                .with(|connection| store::settle_merge_failure(connection, job.id, &failure))?;
        }
        Ok(())
    }

    /// Record a merge observation that cannot complete the current Task.
    fn settle_merge_observation_failure(
        &self,
        job: &crate::store::DeliveryJob,
        failure: &str,
    ) -> Result<()> {
        self.engine
            .with(|connection| store::settle_merge_failure(connection, job.id, failure))
    }

    /// Poll every Task with an observed open pull request.
    pub async fn observe_all(&self) -> Result<()> {
        let Some(client) = self.client.as_ref() else {
            return Ok(());
        };
        if let Err(error) = self.observe_uncertain_merges(false).await {
            eprintln!("usine: cannot observe dispatched merge outcomes: {error}");
        }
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

    /// Refresh one Task explicitly, including any settled dispatched merge.
    pub(crate) async fn refresh_task(&self, task: &Task) -> Result<()> {
        let (Some(settings), Some(pr_number)) = (&task.delivery, task.pr_number) else {
            return Ok(());
        };
        if task.status == TaskStatus::ReviewedPr {
            return self
                .observe(
                    self.client()?,
                    &DeliveryObservation {
                        task_id: task.id,
                        status: task.status,
                        settings: settings.clone(),
                        pr_number,
                        published_sha: task.published_sha.clone(),
                    },
                )
                .await;
        }
        if !task.delivery_pending || task.status.is_terminal() {
            return Ok(());
        }
        let (pull, _, _) = self
            .refresh(task, settings, RefreshPurpose::Observation)
            .await?;
        if pull.merged || pull.state == "closed" {
            let jobs = self
                .engine
                .with(|connection| store::uncertain_merge_jobs(connection))?;
            for job in jobs.iter().filter(|job| job.task_id == task.id) {
                self.resolve_uncertain_merge(self.client()?, job, true, Some(&pull))
                    .await?;
            }
        }
        Ok(())
    }

    /// Read the current Task evidence and apply the shared delivery reconciler.
    pub(crate) fn task_observation(
        &self,
        task_id: i64,
        timed_out: bool,
    ) -> Result<TaskObservation> {
        let mut snapshot = self.engine.with(|connection| {
            let task = store::get_task(connection, task_id)?;
            store::load_delivery_task(connection, task)
        })?;
        let settings = snapshot.task.delivery.as_ref();
        let verdict = match settings {
            Some(settings) if snapshot.task.delivery_pending => {
                reconcile::decide_delivery(settings, &snapshot)
            }
            _ => Decision::Idle,
        };
        let head = snapshot.pr.as_ref().map(|pr| pr.head_sha.as_str());
        let (checks, check_outcome) = match settings.zip(head) {
            Some((settings, sha)) => {
                let mut checks: Vec<_> =
                    reconcile::selected_checks_by_name(settings, &snapshot, sha)
                        .flatten()
                        .cloned()
                        .collect();
                checks.sort_by(|left, right| {
                    left.name
                        .cmp(&right.name)
                        .then(left.run_id.cmp(&right.run_id))
                });
                checks.dedup();
                let outcome = reconcile::selected_check_outcome(settings, &snapshot, sha);
                (checks, Some(outcome))
            }
            None => (Vec::new(), None),
        };
        snapshot.reviews.retain(|review| {
            Some(review.sha.as_str()) == head
                && settings.is_some_and(|settings| {
                    settings
                        .trusted_reviewers
                        .iter()
                        .any(|trusted| trusted.eq_ignore_ascii_case(&review.author))
                })
        });
        let review_authors: std::collections::HashMap<_, _> = snapshot
            .reviews
            .iter()
            .map(|review| (review.review_id, &review.author))
            .collect();
        snapshot.review_comments.retain(|comment| {
            Some(comment.sha.as_str()) == head
                && review_authors
                    .get(&comment.review_id)
                    .is_some_and(|author| author.eq_ignore_ascii_case(&comment.author))
        });
        Ok(TaskObservation {
            task: snapshot.task,
            pr: snapshot.pr,
            checks,
            check_outcome,
            reviews: snapshot.reviews,
            review_comments: snapshot.review_comments,
            verdict,
            timed_out,
        })
    }

    /// Refresh one Campaign's still-open `reviewed_pr` deliveries.
    ///
    /// This is scoped to the Campaign being assessed: merged deliveries are
    /// immutable and historical Campaigns are not polled continuously.
    pub async fn refresh_campaign(&self, campaign_id: i64) -> Result<()> {
        let observations = self
            .engine
            .with(|connection| store::campaign_delivery_observations(connection, campaign_id))?;
        if observations.is_empty() {
            return Ok(());
        }
        let client = self.client()?;
        for observation in observations {
            self.observe_campaign(client, &observation).await?;
        }
        Ok(())
    }

    async fn observe_campaign(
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
        let runs = client
            .list_check_runs(
                &observation.settings.owner,
                &observation.settings.name,
                &head_sha,
            )
            .await?;
        let checks = selected_checks(&observation.settings, &head_sha, &runs);
        let recorded = self.engine.with(|connection| {
            store::refresh_campaign_observation(
                connection,
                observation.task_id,
                observation.published_sha.as_deref(),
                &head_sha,
                &checks,
                &pull_fact(&pull),
            )
        })?;
        if !recorded {
            // The Task left `reviewed_pr` or its published SHA moved while the
            // refresh was in flight. The newer durable facts stand.
            return Ok(());
        }
        Ok(())
    }

    /// Wake the responsible orchestrator for one `COMMENTED` review.
    ///
    /// A running attempt is never duplicated and a successful attempt is
    /// terminal. The bounded payload is written to the configured host
    /// command's stdin. A missing command, a non-zero exit, or a timeout
    /// records a durable failed attempt and keeps the Task in
    /// `awaiting_decision`; later reconciliation retries with bounded backoff.
    pub async fn notify(
        &self,
        task_id: i64,
        sha: &str,
        review_id: i64,
        control: &RunControl,
    ) -> Result<()> {
        self.notify_with_outcome(task_id, sha, review_id, control)
            .await
            .map(|_| ())
    }

    pub(crate) async fn notify_with_outcome(
        &self,
        task_id: i64,
        sha: &str,
        review_id: i64,
        control: &RunControl,
    ) -> Result<NotifyOutcome> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, task_id))?;
        let Some(job) = self.engine.with(|connection| {
            store::start_notify_job(connection, task.repository_id, task_id, sha, review_id)
        })?
        else {
            return Ok(NotifyOutcome::Skipped);
        };
        self.deliver_notify_job(job, sha, control).await
    }

    /// Wake the responsible orchestrator for terminal selected-check failures.
    pub async fn notify_check_failure(
        &self,
        task_id: i64,
        sha: &str,
        failed_run_ids: &[i64],
        control: &RunControl,
    ) -> Result<()> {
        self.notify_check_failure_with_outcome(task_id, sha, failed_run_ids, control)
            .await
            .map(|_| ())
    }

    pub(crate) async fn notify_check_failure_with_outcome(
        &self,
        task_id: i64,
        sha: &str,
        failed_run_ids: &[i64],
        control: &RunControl,
    ) -> Result<NotifyOutcome> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, task_id))?;
        let Some(job) = self.engine.with(|connection| {
            store::start_check_failure_notify_job(
                connection,
                task.repository_id,
                task_id,
                sha,
                failed_run_ids,
            )
        })?
        else {
            return Ok(NotifyOutcome::Skipped);
        };
        self.deliver_notify_job(job, sha, control).await
    }

    /// Wake the responsible orchestrator for one externally changed head.
    ///
    /// This reuses the shared durable attempt lifecycle and current repository
    /// wake command. The payload declares the explicit `adopt` action; a
    /// wakeup failure keeps the Task awaiting a decision.
    pub(crate) async fn notify_adoption_with_outcome(
        &self,
        task_id: i64,
        sha: &str,
        control: &RunControl,
    ) -> Result<NotifyOutcome> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, task_id))?;
        let Some(job) = self.engine.with(|connection| {
            store::start_head_change_notify_job(connection, task.repository_id, task_id, sha)
        })?
        else {
            return Ok(NotifyOutcome::Skipped);
        };
        self.deliver_notify_job(job, sha, control).await
    }

    async fn deliver_notify_job(
        &self,
        job: store::NotifyJob,
        sha: &str,
        control: &RunControl,
    ) -> Result<NotifyOutcome> {
        // Each new attempt uses the repository's current wake command so an
        // operator can configure or repair it after the Task was admitted.
        // The payload keeps the Task's bound trigger identity and exact head.
        let Some(command) = self.engine.with(|connection| {
            store::get_repository(connection, job.repository_id)
                .map(|repository| repository.wake_command)
        })?
        else {
            let failure = "responsible orchestrator wakeup is not configured; \
                 set a wake command in the repository delivery settings"
                .to_owned();
            self.engine.with(|connection| {
                store::finish_notify_job(connection, job.id, CodeJobStatus::Failed, Some(&failure))
            })?;
            return Err(Error::unavailable(failure));
        };
        let payload = serde_json::to_string(&job.payload)?;
        let wake = match job.payload.action {
            store::NotifyAction::Adopt => {
                run_adopt_wake_command(
                    &command,
                    &payload,
                    job.task_id,
                    sha,
                    job.payload.published_sha.as_deref(),
                    control,
                )
                .await
            }
            store::NotifyAction::Review if job.review_id == 0 => {
                run_check_failure_wake_command(
                    &command,
                    &payload,
                    job.task_id,
                    sha,
                    &job.failed_run_ids,
                    control,
                )
                .await
            }
            store::NotifyAction::Review => {
                run_wake_command(&command, &payload, job.task_id, sha, job.review_id, control).await
            }
        };
        match wake {
            WakeRun::Succeeded => {
                self.engine.with(|connection| {
                    store::finish_notify_job(connection, job.id, CodeJobStatus::Succeeded, None)
                })?;
                Ok(NotifyOutcome::Delivered)
            }
            WakeRun::Failed(failure) => {
                self.engine.with(|connection| {
                    store::finish_notify_job(
                        connection,
                        job.id,
                        CodeJobStatus::Failed,
                        Some(&truncate(failure.clone())),
                    )
                })?;
                Err(Error::unavailable(failure))
            }
            WakeRun::Cancelled => {
                self.engine.with(|connection| {
                    store::finish_notify_job(connection, job.id, CodeJobStatus::Cancelled, None)
                })?;
                Err(Error::conflict(
                    "task cancellation stopped the orchestrator wakeup",
                ))
            }
            WakeRun::Interrupted => {
                self.engine.with(|connection| {
                    store::finish_notify_job(connection, job.id, CodeJobStatus::Interrupted, None)
                })?;
                Err(Error::conflict(
                    "daemon shutdown interrupted the orchestrator wakeup; the Task remains \
                     awaiting a decision",
                ))
            }
        }
    }

    /// Wake the responsible orchestrator once for one Campaign evidence frontier.
    ///
    /// Campaign assessment reuses T6's deduplicated notify channel and host
    /// wake command. A missing command or failed wakeup never accepts a Goal.
    pub async fn notify_campaign(
        &self,
        campaign_id: i64,
        trigger: &str,
        control: &RunControl,
    ) -> Result<()> {
        let Some(job) = self.engine.with(|connection| {
            store::start_campaign_notify_job(connection, campaign_id, trigger)
        })?
        else {
            return Ok(());
        };
        let Some(command) = self
            .engine
            .with(|connection| store::campaign_wake_command(connection, campaign_id))?
        else {
            let failure = "campaign assessment wakeup is not configured; \
                 set a wake command in the repository delivery settings"
                .to_owned();
            self.engine.with(|connection| {
                store::finish_campaign_notify_job(
                    connection,
                    job.id,
                    CodeJobStatus::Failed,
                    Some(&failure),
                )
            })?;
            return Err(Error::unavailable(failure));
        };
        let payload = serde_json::to_string(&job.payload)?;
        match run_campaign_wake_command(&command, &payload, campaign_id, &job.trigger, control)
            .await
        {
            WakeRun::Succeeded => {
                self.engine.with(|connection| {
                    store::finish_campaign_notify_job(
                        connection,
                        job.id,
                        CodeJobStatus::Succeeded,
                        None,
                    )
                })?;
                Ok(())
            }
            WakeRun::Failed(failure) => {
                self.engine.with(|connection| {
                    store::finish_campaign_notify_job(
                        connection,
                        job.id,
                        CodeJobStatus::Failed,
                        Some(&truncate(failure.clone())),
                    )
                })?;
                Err(Error::unavailable(failure))
            }
            WakeRun::Cancelled => {
                self.engine.with(|connection| {
                    store::finish_campaign_notify_job(
                        connection,
                        job.id,
                        CodeJobStatus::Cancelled,
                        None,
                    )
                })?;
                Err(Error::conflict(
                    "cancellation stopped the campaign assessment wakeup",
                ))
            }
            WakeRun::Interrupted => {
                self.engine.with(|connection| {
                    store::finish_campaign_notify_job(
                        connection,
                        job.id,
                        CodeJobStatus::Interrupted,
                        None,
                    )
                })?;
                Err(Error::conflict(
                    "daemon shutdown interrupted the campaign assessment wakeup",
                ))
            }
        }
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
        if observation.status == TaskStatus::ReviewedPr {
            return self.observe_reviewed_pr(observation, pull).await;
        }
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
                submitted_at: review.submitted_at,
            })
            .collect::<Vec<_>>();
        let comments = client
            .list_review_comments(
                &observation.settings.owner,
                &observation.settings.name,
                observation.pr_number,
            )
            .await?;
        let comments = review_comments(comments);
        let runs = client
            .list_check_runs(
                &observation.settings.owner,
                &observation.settings.name,
                &head_sha,
            )
            .await?;
        let checks = selected_checks(&observation.settings, &head_sha, &runs);
        let recorded = self.engine.with(|connection| {
            store::record_observation(
                connection,
                observation.task_id,
                observation.published_sha.as_deref(),
                &head_sha,
                &reviews,
                &comments,
                &checks,
                &pull_fact(&pull),
            )
        })?;
        if !recorded {
            // A publication moved the head while this poll was in flight, or
            // the Task left delivery. The newer durable facts stand.
            return Ok(());
        }
        Ok(())
    }

    /// Record the observed state of a Task that already reached `reviewed_pr`.
    ///
    /// The PR facts are always recorded so a closed or mismatched pull request
    /// leaves the observation set instead of being polled again. Only an exact
    /// matching merge with a readable integrated commit moves the Task to
    /// `merged`.
    async fn observe_reviewed_pr(
        &self,
        observation: &DeliveryObservation,
        pull: PullRequestObservation,
    ) -> Result<()> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, observation.task_id))?;
        if task.status != TaskStatus::ReviewedPr {
            return Ok(());
        }
        self.record_pull_request(task.id, pull.clone())?;
        if !pull.merged {
            return Ok(());
        }
        let Some(candidate_sha) = task.candidate_sha.as_deref() else {
            return Ok(());
        };
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::internal(format!("task {} has no stable branch", task.id)))?;
        if verify_merged_pull(
            &pull,
            candidate_sha,
            &observation.settings.base_branch,
            branch,
        )
        .is_err()
        {
            return Ok(());
        }
        let Some(merge_commit_sha) = integrated_merge_commit(&pull) else {
            return Ok(());
        };
        self.engine.with(|connection| {
            store::mark_task_merged(connection, task.id, Some(merge_commit_sha))
        })?;
        Ok(())
    }

    fn record_pull_request(&self, task_id: i64, pull: PullRequestObservation) -> Result<()> {
        self.engine
            .with(|connection| store::record_pull_request(connection, task_id, &pull_fact(&pull)))
    }

    fn delivery_context(
        &self,
        task_id: i64,
        expected_sha: &str,
    ) -> Result<(Task, String, DeliverySettings)> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, task_id))?;
        if !matches!(
            task.status,
            TaskStatus::Checked | TaskStatus::AwaitingDecision
        ) || !task.delivery_pending
        {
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
        self.client()?;
        Ok((task, repository.common_dir, settings))
    }
}

async fn pull_request_title(task: &Task, common_dir: &str) -> Result<String> {
    let title = if let Some(title) = task
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
    {
        title.trim().to_owned()
    } else if let Some(item) = task.acceptance.iter().find(|item| !item.trim().is_empty()) {
        item.trim().to_owned()
    } else if let Some(candidate) = task.candidate_sha.as_deref() {
        git::commit_subject(common_dir, candidate)
            .await?
            .unwrap_or_else(|| format!("Usine task {}", task.id))
    } else {
        format!("Usine task {}", task.id)
    };
    Ok(fit_github_title(title))
}

/// GitHub rejects pull request titles longer than 256 characters.
fn fit_github_title(title: String) -> String {
    const MAX_CHARACTERS: usize = 256;
    if title.chars().count() <= MAX_CHARACTERS {
        return title;
    }
    let mut fitted = title.chars().take(MAX_CHARACTERS - 1).collect::<String>();
    fitted.push('…');
    fitted
}

fn pull_request_body(task: &Task, checks: &[CheckEvidence]) -> String {
    let mut body = String::new();
    body.push_str(&format!("Usine task {}\n\n", task.id));
    if let Some(title) = task
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
    {
        body.push_str(&format!("## {}\n\n", title.trim()));
    }
    if let Some(instructions) = task
        .instructions
        .as_deref()
        .filter(|instructions| !instructions.trim().is_empty())
    {
        body.push_str("## Instructions\n\n");
        body.push_str(instructions.trim());
        body.push_str("\n\n");
    }
    body.push_str("## Acceptance\n\n");
    if task.acceptance.is_empty() {
        body.push_str("No acceptance items were supplied.\n\n");
    } else {
        for item in &task.acceptance {
            body.push_str(&format!("- [ ] {}\n", item.trim()));
        }
        body.push('\n');
    }
    if !task.acceptance_checks.is_empty() {
        body.push_str("## Acceptance checks\n\n");
        for check in &task.acceptance_checks {
            body.push_str(&format!("- {}: `{}`\n", check.id, check.command));
        }
        body.push('\n');
    }
    if let Some(candidate) = &task.candidate_sha {
        body.push_str("## Frozen candidate\n\n");
        body.push_str(&format!("Frozen SHA: `{candidate}`\n\n"));
    }
    append_local_verification(&mut body, checks);
    body
}

fn append_local_verification(body: &mut String, checks: &[CheckEvidence]) {
    body.push_str("## Local verification\n\n");
    if checks.is_empty() {
        body.push_str("No local check evidence was recorded.\n");
    } else {
        for check in checks {
            let status = match check.status {
                CheckStatus::Passed => "passed",
                CheckStatus::Failed => "failed",
            };
            body.push_str(&format!(
                "- {status} {} `{}`: `{}`\n",
                check.kind_text(),
                check.id,
                check.command
            ));
        }
    }
}

#[derive(Debug)]
enum WakeRun {
    Succeeded,
    Failed(String),
    Cancelled,
    Interrupted,
}

/// Run one configured host wake command for a `COMMENTED` review.
async fn run_wake_command(
    command: &str,
    payload: &str,
    task_id: i64,
    sha: &str,
    review_id: i64,
    control: &RunControl,
) -> WakeRun {
    run_wake_command_with_environment(
        command,
        payload,
        &[
            ("USINE_TASK_ID", task_id.to_string()),
            ("USINE_NOTIFY_SHA", sha.to_owned()),
            ("USINE_NOTIFY_REVIEW_ID", review_id.to_string()),
        ],
        control,
    )
    .await
}

/// Run one configured host wake command for terminal selected-check failures.
/// Run one configured host wake command for an externally changed head.
async fn run_adopt_wake_command(
    command: &str,
    payload: &str,
    task_id: i64,
    sha: &str,
    published_sha: Option<&str>,
    control: &RunControl,
) -> WakeRun {
    run_wake_command_with_environment(
        command,
        payload,
        &[
            ("USINE_TASK_ID", task_id.to_string()),
            ("USINE_NOTIFY_SHA", sha.to_owned()),
            ("USINE_NOTIFY_ACTION", "adopt".to_owned()),
            (
                "USINE_NOTIFY_PUBLISHED_SHA",
                published_sha.unwrap_or_default().to_owned(),
            ),
        ],
        control,
    )
    .await
}

async fn run_check_failure_wake_command(
    command: &str,
    payload: &str,
    task_id: i64,
    sha: &str,
    failed_run_ids: &[i64],
    control: &RunControl,
) -> WakeRun {
    let failed_run_ids = failed_run_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    run_wake_command_with_environment(
        command,
        payload,
        &[
            ("USINE_TASK_ID", task_id.to_string()),
            ("USINE_NOTIFY_SHA", sha.to_owned()),
            ("USINE_NOTIFY_REVIEW_ID", "0".to_owned()),
            ("USINE_NOTIFY_FAILED_RUN_IDS", failed_run_ids),
        ],
        control,
    )
    .await
}

/// Run one configured host wake command for a Campaign evidence frontier.
async fn run_campaign_wake_command(
    command: &str,
    payload: &str,
    campaign_id: i64,
    trigger: &str,
    control: &RunControl,
) -> WakeRun {
    run_wake_command_with_environment(
        command,
        payload,
        &[
            ("USINE_CAMPAIGN_ID", campaign_id.to_string()),
            ("USINE_CAMPAIGN_TRIGGER", trigger.to_owned()),
        ],
        control,
    )
    .await
}

async fn run_wake_command_with_environment(
    command: &str,
    payload: &str,
    environment: &[(&str, String)],
    control: &RunControl,
) -> WakeRun {
    if control.cancel.is_cancelled() {
        return WakeRun::Cancelled;
    }
    if control.shutdown.is_cancelled() {
        return WakeRun::Interrupted;
    }
    let mut process = Command::new("sh");
    process.arg("-c").arg(command);
    for (name, value) in environment {
        process.env(name, value);
    }
    let mut child = match process
        .env_remove("USINE_GITHUB_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return WakeRun::Failed(format!(
                "cannot start responsible orchestrator wakeup: {error}"
            ));
        }
    };
    let Some(mut stdin) = child.stdin.take() else {
        return WakeRun::Failed("orchestrator wakeup has no stdin".to_owned());
    };
    let Some(stderr) = child.stderr.take() else {
        return WakeRun::Failed("orchestrator wakeup has no captured stderr".to_owned());
    };
    let payload = payload.to_owned();
    let execution = async move {
        let write = async move {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.shutdown().await
        };
        let (write, stderr, status) = tokio::join!(
            write,
            crate::sandbox::capture_bounded(stderr, MAX_WAKE_DIAGNOSTIC_BYTES),
            child.wait(),
        );
        match (stderr, status) {
            (Ok((stderr, truncated)), Ok(status)) => {
                let mut stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
                if truncated {
                    stderr.push('…');
                }
                if !status.success() {
                    return WakeRun::Failed(format!(
                        "responsible orchestrator wakeup exited with {}: {stderr}",
                        status
                            .code()
                            .map_or_else(|| "a signal".to_owned(), |code| code.to_string())
                    ));
                }
                match write {
                    Ok(()) => WakeRun::Succeeded,
                    Err(error) => WakeRun::Failed(format!(
                        "responsible orchestrator wakeup closed stdin before its payload \
                         was written: {error}"
                    )),
                }
            }
            (Err(error), _) | (_, Err(error)) => {
                WakeRun::Failed(format!("responsible orchestrator wakeup failed: {error}"))
            }
        }
    };
    tokio::pin!(execution);
    tokio::select! {
        biased;
        _ = control.cancel.cancelled() => WakeRun::Cancelled,
        _ = control.shutdown.cancelled() => WakeRun::Interrupted,
        result = tokio::time::timeout(WAKE_TIMEOUT, &mut execution) => match result {
            Ok(result) => result,
            Err(_) => WakeRun::Failed(
                "responsible orchestrator wakeup exceeded its maximum duration".to_owned(),
            ),
        },
    }
}

/// Whether a rejected merge can be repaired by synchronizing with the base.
///
/// GitHub reports both an outdated base and a genuine conflict through the
/// merge endpoint. Only those rejections are recoverable here; a rule or
/// permission rejection must still fail closed.
fn merge_needs_sync(pull: &PullRequestObservation, failure: &str) -> bool {
    if !is_exact_sha(&pull.base_sha) {
        return false;
    }
    let state = pull.mergeable_state.as_deref();
    if state == Some("dirty") {
        return true;
    }
    let failure = failure.to_ascii_lowercase();
    if [
        "base branch was modified",
        "base branch was updated",
        "base was modified",
    ]
    .iter()
    .any(|diagnostic| failure.contains(diagnostic))
    {
        return true;
    }
    // A behind pull request was attempted first. If GitHub still rejects it
    // as generically not mergeable, the observed base advance is the evidence.
    // Without `behind` or `dirty`, the same rejection can be policy and stays
    // terminal.
    state == Some("behind") && failure.contains("not mergeable")
}

fn is_exact_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn pull_fact(pull: &PullRequestObservation) -> PullRequestFact {
    PullRequestFact {
        number: pull.number,
        url: pull.url.clone(),
        state: pull.state.clone(),
        head_sha: pull.head_sha.clone(),
        head_ref: pull.head_ref.clone(),
        base_branch: pull.base_branch.clone(),
        base_sha: pull.base_sha.clone(),
        mergeable_state: pull.mergeable_state.clone(),
        merged: pull.merged,
        merge_commit_sha: pull.merge_commit_sha.clone(),
    }
}

/// The commit GitHub actually integrated, when the observed fact carries one.
fn integrated_merge_commit(pull: &PullRequestObservation) -> Option<&str> {
    pull.merge_commit_sha
        .as_deref()
        .filter(|sha| !sha.is_empty())
}

/// Keep only comments that belong to a native review.
///
/// Standalone issue-style comments and review comments without a review are
/// dropped before they reach repair feedback selection.
fn review_comments(
    comments: Vec<crate::github::ReviewCommentObservation>,
) -> Vec<ReviewCommentFact> {
    comments
        .into_iter()
        .filter_map(|comment| {
            comment.review_id.map(|review_id| ReviewCommentFact {
                comment_id: comment.id,
                review_id,
                sha: comment.sha,
                author: comment.author,
                path: comment.path,
                line: comment.line,
                body: truncate(comment.body),
            })
        })
        .collect()
}

fn selected_checks(
    settings: &DeliverySettings,
    head_sha: &str,
    runs: &[crate::github::CheckObservation],
) -> Vec<CheckFact> {
    let mut selected = std::collections::BTreeMap::new();
    for name in &settings.checks {
        for run in runs.iter().filter(|run| run.name == *name) {
            selected.insert(
                run.id,
                CheckFact {
                    sha: head_sha.to_owned(),
                    name: run.name.clone(),
                    run_id: run.id,
                    check_suite_id: run.check_suite_id,
                    status: run.status.clone(),
                    conclusion: run.conclusion.clone(),
                },
            );
        }
    }
    selected.into_values().collect()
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

// Render a manual refusal after reconciliation has declined the requested merge.
fn explain_merge_refusal(
    settings: &DeliverySettings,
    snapshot: &DeliveryTaskSnapshot,
    candidate: &str,
    decision: &Decision,
) -> Error {
    let task_id = snapshot.task.id;
    let Some(pr) = &snapshot.pr else {
        return Error::conflict(format!("task {task_id} has no observed pull request"));
    };
    let number = pr.number;
    let reason = match decision {
        Decision::StartSyncCodeJob { base_sha, .. } => {
            let state = pr.mergeable_state.as_deref().unwrap_or("unknown");
            format!(
                "pull request #{number} requires synchronization with base {base_sha} before merge (mergeability {state})"
            )
        }
        Decision::StartPublishJob { .. } => {
            format!("publish verified candidate {candidate} for task {task_id} before merging")
        }
        Decision::ConfirmMerged { .. } => {
            format!("pull request #{number} is already merged at the verified candidate")
        }
        Decision::FinishReviewedPr { .. } => format!("task {task_id} is not authorized to merge"),
        Decision::StartNotifyJob { review_id, .. } => {
            format!("trusted review #{review_id} on pull request #{number} awaits a decision")
        }
        Decision::StartRepairCodeJob { review_id, .. } => {
            if snapshot
                .reviews_for(candidate)
                .any(|review| review.review_id == *review_id && review.state == "CHANGES_REQUESTED")
            {
                format!("trusted review #{review_id} requests changes to pull request #{number}")
            } else {
                format!("trusted review #{review_id} has a repair decision")
            }
        }
        Decision::StartMergeJob { .. } => {
            format!(
                "observed pull request #{number} does not match the requested merge for task {task_id}"
            )
        }
        Decision::Idle if pr.merged => {
            return Error::busy(format!(
                "pull request #{number} merged and is awaiting an integrated commit"
            ));
        }
        Decision::Idle if snapshot.merge_dispatched => {
            return Error::busy(format!(
                "a dispatched merge for task {task_id} is awaiting its outcome"
            ));
        }
        _ if pr.head_sha != candidate => {
            format!(
                "pull request #{number} head {} does not match verified candidate {candidate}",
                pr.head_sha
            )
        }
        Decision::Idle if snapshot.campaign_abandoned => {
            format!("task {task_id} belongs to an abandoned campaign")
        }
        Decision::Idle
            if snapshot
                .sync_attempt(candidate, &pr.base_sha)
                .is_some_and(|attempt| attempt.status == CodeJobStatus::Running) =>
        {
            return Error::busy(format!(
                "synchronization with base {} is running for pull request #{number}",
                pr.base_sha
            ));
        }
        Decision::Idle
            if (pr.mergeable_state.as_deref() == Some("dirty")
                || snapshot.sync_requested(candidate, &pr.base_sha))
                && snapshot
                    .sync_attempt(candidate, &pr.base_sha)
                    .is_some_and(|attempt| attempt.status == CodeJobStatus::Succeeded) =>
        {
            format!(
                "pull request #{number} remains blocked after synchronizing {candidate} with base {}",
                pr.base_sha
            )
        }
        _ => return explain_review_or_check_refusal(settings, snapshot, candidate, number),
    };
    Error::conflict(reason)
}

fn explain_review_or_check_refusal(
    settings: &DeliverySettings,
    snapshot: &DeliveryTaskSnapshot,
    candidate: &str,
    number: i64,
) -> Error {
    let reviews = snapshot.reviews_for(candidate);
    if let Some(review) =
        reconcile::latest_unresolved_changes_requested(reviews, &settings.trusted_reviewers)
    {
        return Error::conflict(format!(
            "trusted review #{} requests changes to pull request #{number}",
            review.review_id
        ));
    }
    match reconcile::selected_check_outcome(settings, snapshot, candidate) {
        SelectedCheckOutcome::Failed(failures) => {
            if let Some(check) = failures.first() {
                let conclusion = check.conclusion.as_deref().unwrap_or("no conclusion");
                return Error::conflict(format!(
                    "selected check {} (run #{}) completed with {conclusion}",
                    check.name, check.run_id
                ));
            }
        }
        SelectedCheckOutcome::Pending => {
            let groups = reconcile::selected_checks_by_name(settings, snapshot, candidate);
            for (name, mut latest) in settings.checks.iter().zip(groups) {
                if latest.len() == 0 {
                    return Error::conflict(format!(
                        "selected check {name} has not reported for {candidate}"
                    ));
                }
                if let Some(check) =
                    latest.find(|check| !check.status.eq_ignore_ascii_case("completed"))
                {
                    return Error::conflict(format!(
                        "selected check {name} (run #{}) is {}",
                        check.run_id, check.status
                    ));
                }
            }
        }
        SelectedCheckOutcome::Passed => {}
    }
    let comment =
        reconcile::latest_commented(snapshot.reviews_for(candidate), &settings.trusted_reviewers);
    Error::conflict(match comment {
        Some(review)
            if snapshot.decisions.iter().any(|decision| {
                decision.sha == candidate
                    && decision.review_id == review.review_id
                    && decision.decision == TaskDecision::Repair
            }) =>
        {
            format!("trusted review #{} has a repair decision", review.review_id)
        }
        Some(review) => format!(
            "trusted review #{} does not authorize merge for pull request #{number}",
            review.review_id
        ),
        None => format!(
            "pull request #{number} has no trusted approval or merge decision at {candidate}"
        ),
    })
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
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    use super::{
        DeliveryRuntime, NotifyOutcome, WakeRun, pull_request_body, pull_request_title,
        run_wake_command,
    };
    use crate::codejob::{CodeJobRequest, Engine, RunControl};
    use crate::github::GitHubClient;
    use crate::store::{
        self, CodeJobStatus, DeliverySettings, TaskAuthorization, TaskStatus, admit_task,
        finish_code_job, record_code_job_candidate, register_repository, start_code_job,
    };

    const FAKE_MSB_SCRIPT: &str = r#"#!/bin/sh
set -u
command="${1:-}"
[ "$#" -gt 0 ] && shift
case "$command" in
  --version)
    printf 'msb fake\n'
    exit 0
    ;;
  list)
    exit 0
    ;;
  rm|remove)
    exit 0
    ;;
  run)
    brief=""
    exchange=""
    envs=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --name|--max-duration)
          shift 2
          ;;
        --no-tty|--quiet)
          shift
          ;;
        --mount-dir)
          case "$2" in
            *:/usine/brief:ro) brief="${2%:/usine/brief:ro}" ;;
            *:/usine/exchange) exchange="${2%:/usine/exchange}" ;;
          esac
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
    work="$(mktemp -d)"
    envfile="$(mktemp)"
    printf '%s' "$envs" > "$envfile"
    set -a
    . "$envfile"
    set +a
    export USINE_BRIEF="$brief" USINE_EXCHANGE="$exchange" USINE_WORK="$work"
    if [ "$1" = "/bin/bash" ]; then
      case "$2" in
        /usine/brief/*) set -- "$1" "$brief${2#/usine/brief}" ;;
      esac
    fi
    ( "$@" )
    status=$?
    rm -rf "$work" "$envfile"
    exit "$status"
    ;;
esac
exit 0
"#;

    const FAKE_OPENCODE_SCRIPT: &str = r#"#!/bin/sh
set -u
if [ -f README.md ]; then
  printf 'resolved\n' > README.md
fi
git add -A
git -c user.name='Usine Test' -c user.email='usine@example.invalid' \
  commit -qm 'resolve synchronization conflict'
exit 0
"#;

    #[derive(Clone)]
    struct FakeGitHub {
        base: Arc<Mutex<String>>,
        base_sha: Arc<Mutex<String>>,
        head_sha: Arc<Mutex<String>>,
        pulls: Arc<Mutex<Vec<Value>>>,
        reviews: Arc<Mutex<Vec<Value>>>,
        comments: Arc<Mutex<Vec<Value>>>,
        issue_comments: Arc<Mutex<Vec<Value>>>,
        issue_comment_failure: Arc<AtomicBool>,
        checks: Arc<Mutex<Vec<Value>>>,
        review_error: Arc<Mutex<Option<StatusCode>>>,
        pull_search_failure: Arc<AtomicBool>,
        merge_5xx: Arc<AtomicBool>,
        merge_5xx_after_success: Arc<AtomicBool>,
        creates: Arc<AtomicUsize>,
        create_race: Arc<AtomicBool>,
        updates: Arc<Mutex<Vec<Value>>>,
        merges: Arc<Mutex<Vec<Value>>>,
        hold_pull_search: Arc<AtomicBool>,
        pull_search_started: Arc<Notify>,
        pull_search_release: Arc<Notify>,
        hold_pull_observation: Arc<AtomicBool>,
        pull_observation_started: Arc<Notify>,
        hold_merge_response: Arc<AtomicBool>,
        merge_response_started: Arc<Notify>,
        merge_response_release: Arc<Notify>,
        merge_without_sha: Arc<AtomicBool>,
        observed_merge_commit: Arc<Mutex<Option<String>>>,
        merge_moves_head_to: Arc<Mutex<Option<String>>>,
        merge_conflict: Arc<AtomicBool>,
        merge_not_mergeable: Arc<AtomicBool>,
    }

    async fn list_pulls(State(state): State<FakeGitHub>) -> (StatusCode, Json<Value>) {
        if state.pull_search_failure.swap(false, Ordering::SeqCst) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "pull requests unavailable" })),
            );
        }
        if state.hold_pull_search.load(Ordering::SeqCst) {
            state.pull_search_started.notify_one();
            state.pull_search_release.notified().await;
        }
        (
            StatusCode::OK,
            Json(Value::Array(state.pulls.lock().expect("pulls").clone())),
        )
    }

    async fn list_reviews(State(state): State<FakeGitHub>) -> (StatusCode, Json<Value>) {
        if let Some(status) = *state.review_error.lock().expect("review error") {
            return (status, Json(json!({ "message": "reviews unavailable" })));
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

    async fn list_comments(State(state): State<FakeGitHub>) -> Json<Value> {
        Json(Value::Array(
            state.comments.lock().expect("comments").clone(),
        ))
    }

    async fn post_issue_comment(
        State(state): State<FakeGitHub>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        if state.issue_comment_failure.swap(false, Ordering::SeqCst) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "comments unavailable" })),
            );
        }
        state
            .issue_comments
            .lock()
            .expect("issue comments")
            .push(body);
        (StatusCode::CREATED, Json(json!({ "id": 1 })))
    }

    async fn create_pull(
        State(state): State<FakeGitHub>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        state.creates.fetch_add(1, Ordering::SeqCst);
        let race = state.create_race.swap(false, Ordering::SeqCst);
        let pull = json!({
            "number": 1,
            "html_url": format!("{}/pull/1", state.base.lock().expect("base")),
            "title": if race { json!("Concurrent PR") } else { body["title"].clone() },
            "body": if race { json!("## Concurrent edits\n\n- [x] Keep this") } else { body["body"].clone() },
            "state": "open",
            "merged": false,
            "mergeable_state": "clean",
            "head": {
                "sha": state.head_sha.lock().expect("head").clone(),
                "ref": body["head"].as_str().unwrap_or("usine/test-namespace/task-1"),
            },
            "base": {
                "sha": state.base_sha.lock().expect("base sha").clone(),
                "ref": body["base"].as_str().unwrap_or("main"),
            },
        });
        *state.pulls.lock().expect("pulls") = vec![pull.clone()];
        if race {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "message": "A pull request already exists" })),
            )
        } else {
            (StatusCode::CREATED, Json(pull))
        }
    }

    async fn update_pull(
        State(state): State<FakeGitHub>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        state.updates.lock().expect("updates").push(body.clone());
        match state.pulls.lock().expect("pulls").first_mut() {
            Some(pull) => {
                pull["title"] = body["title"].clone();
                pull["body"] = body["body"].clone();
                (StatusCode::OK, Json(pull.clone()))
            }
            None => (
                StatusCode::NOT_FOUND,
                Json(json!({ "message": "not found" })),
            ),
        }
    }

    async fn get_pull(State(state): State<FakeGitHub>) -> (StatusCode, Json<Value>) {
        if state.hold_pull_observation.swap(false, Ordering::SeqCst) {
            state.pull_observation_started.notify_one();
            std::future::pending::<()>().await;
        }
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
        let requested_sha = body["sha"].clone();
        state.merges.lock().expect("merges").push(body);
        if let Some(moved) = state
            .merge_moves_head_to
            .lock()
            .expect("moved merge head")
            .take()
        {
            if let Some(pull) = state.pulls.lock().expect("pulls").first_mut() {
                pull["head"]["sha"] = json!(moved);
            }
        }
        if state.merge_not_mergeable.swap(false, Ordering::SeqCst) {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(json!({ "message": "Pull Request is not mergeable" })),
            );
        }
        if state.merge_conflict.swap(false, Ordering::SeqCst) {
            if let Some(pull) = state.pulls.lock().expect("pulls").first_mut() {
                pull["mergeable_state"] = json!("dirty");
            }
            return (
                StatusCode::CONFLICT,
                Json(
                    json!({ "message": "Base branch was modified. Review and try the merge again." }),
                ),
            );
        }
        if state.hold_merge_response.load(Ordering::SeqCst) {
            state.merge_response_started.notify_one();
            state.merge_response_release.notified().await;
            return (
                StatusCode::CONFLICT,
                Json(json!({ "message": "merge rejected" })),
            );
        }
        if state.merge_5xx_after_success.load(Ordering::SeqCst) {
            if let Some(pull) = state.pulls.lock().expect("pulls").first_mut() {
                pull["state"] = json!("closed");
                pull["merged"] = json!(true);
                pull["merge_commit_sha"] = requested_sha.clone();
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "ambiguous merge" })),
            );
        }
        if state.merge_5xx.load(Ordering::SeqCst) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "merge unavailable" })),
            );
        }
        if state.merge_without_sha.load(Ordering::SeqCst) {
            let observed = state
                .observed_merge_commit
                .lock()
                .expect("observed")
                .clone();
            if let Some(pull) = state.pulls.lock().expect("pulls").first_mut() {
                pull["state"] = json!("closed");
                pull["merged"] = json!(true);
                match observed {
                    Some(sha) => pull["merge_commit_sha"] = json!(sha),
                    None => {
                        pull.as_object_mut()
                            .expect("pull object")
                            .remove("merge_commit_sha");
                    }
                }
            }
            return (StatusCode::OK, Json(json!({ "merged": true })));
        }
        (
            StatusCode::OK,
            Json(json!({
                "merged": true,
                "sha": state.head_sha.lock().expect("head").clone(),
            })),
        )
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

    fn write_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).expect("fake executable");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("fake executable mode");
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
        comments: Arc<Mutex<Vec<Value>>>,
        issue_comments: Arc<Mutex<Vec<Value>>>,
        issue_comment_failure: Arc<AtomicBool>,
        checks: Arc<Mutex<Vec<Value>>>,
        review_error: Arc<Mutex<Option<StatusCode>>>,
        pull_search_failure: Arc<AtomicBool>,
        merge_5xx: Arc<AtomicBool>,
        merge_5xx_after_success: Arc<AtomicBool>,
        creates: Arc<AtomicUsize>,
        create_race: Arc<AtomicBool>,
        updates: Arc<Mutex<Vec<Value>>>,
        merges: Arc<Mutex<Vec<Value>>>,
        hold_pull_search: Arc<AtomicBool>,
        pull_search_started: Arc<Notify>,
        pull_search_release: Arc<Notify>,
        hold_pull_observation: Arc<AtomicBool>,
        pull_observation_started: Arc<Notify>,
        hold_merge_response: Arc<AtomicBool>,
        merge_response_started: Arc<Notify>,
        merge_response_release: Arc<Notify>,
        merge_without_sha: Arc<AtomicBool>,
        observed_merge_commit: Arc<Mutex<Option<String>>>,
        merge_moves_head_to: Arc<Mutex<Option<String>>>,
        merge_conflict: Arc<AtomicBool>,
        merge_not_mergeable: Arc<AtomicBool>,
        runtime: Arc<DeliveryRuntime>,
        task_id: i64,
        candidate: String,
        repository_path: PathBuf,
        remote_path: PathBuf,
        server: tokio::task::JoinHandle<()>,
    }

    impl Fixture {
        async fn new(merge: bool) -> Self {
            Self::with_merge_method(merge, crate::store::MergeMethod::Merge).await
        }

        async fn with_merge_method(merge: bool, merge_method: crate::store::MergeMethod) -> Self {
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
            .expect("commit author");
            store::set_delivery_settings(
                &mut connection,
                repository.id,
                &DeliverySettings {
                    owner: "o".to_owned(),
                    name: "r".to_owned(),
                    base_branch: "main".to_owned(),
                    trusted_reviewers: vec!["compte-rendu".to_owned()],
                    checks: vec!["compte-rendu".to_owned()],
                    wake_command: None,
                    merge_method,
                },
            )
            .expect("settings");
            assert_eq!(base.len(), 40);
            let task = store::admit_task_with(
                &mut connection,
                &store::NewTask {
                    repository_id: repository.id,
                    base_sha: base.clone(),
                    title: Some("Verify publication".to_owned()),
                    instructions: Some("Keep the proposed change reviewable.".to_owned()),
                    acceptance: vec!["The candidate passes local checks.".to_owned()],
                    acceptance_checks: Vec::new(),
                    authorization: TaskAuthorization { merge },
                },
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
                &[store::CheckEvidence {
                    id: "project".to_owned(),
                    kind: store::CheckKind::Project,
                    command: "true".to_owned(),
                    status: store::CheckStatus::Passed,
                    exit_code: Some(0),
                    output: String::new(),
                }],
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
                base_sha: Arc::new(Mutex::new(base.clone())),
                head_sha: Arc::new(Mutex::new(candidate.clone())),
                pulls: Arc::new(Mutex::new(Vec::new())),
                reviews: Arc::new(Mutex::new(Vec::new())),
                comments: Arc::new(Mutex::new(Vec::new())),
                issue_comments: Arc::new(Mutex::new(Vec::new())),
                issue_comment_failure: Arc::new(AtomicBool::new(false)),
                checks: Arc::new(Mutex::new(Vec::new())),
                review_error: Arc::new(Mutex::new(None)),
                pull_search_failure: Arc::new(AtomicBool::new(false)),
                merge_5xx: Arc::new(AtomicBool::new(false)),
                merge_5xx_after_success: Arc::new(AtomicBool::new(false)),
                creates: Arc::new(AtomicUsize::new(0)),
                create_race: Arc::new(AtomicBool::new(false)),
                updates: Arc::new(Mutex::new(Vec::new())),
                merges: Arc::new(Mutex::new(Vec::new())),
                hold_pull_search: Arc::new(AtomicBool::new(false)),
                pull_search_started: Arc::new(Notify::new()),
                pull_search_release: Arc::new(Notify::new()),
                hold_pull_observation: Arc::new(AtomicBool::new(false)),
                pull_observation_started: Arc::new(Notify::new()),
                hold_merge_response: Arc::new(AtomicBool::new(false)),
                merge_response_started: Arc::new(Notify::new()),
                merge_response_release: Arc::new(Notify::new()),
                merge_without_sha: Arc::new(AtomicBool::new(false)),
                observed_merge_commit: Arc::new(Mutex::new(None)),
                merge_moves_head_to: Arc::new(Mutex::new(None)),
                merge_conflict: Arc::new(AtomicBool::new(false)),
                merge_not_mergeable: Arc::new(AtomicBool::new(false)),
            };
            let router = Router::new()
                .route("/repos/o/r/pulls", get(list_pulls).post(create_pull))
                .route("/repos/o/r/pulls/1", get(get_pull).patch(update_pull))
                .route("/repos/o/r/pulls/1/reviews", get(list_reviews))
                .route("/repos/o/r/pulls/1/comments", get(list_comments))
                .route("/repos/o/r/issues/1/comments", post(post_issue_comment))
                .route("/repos/o/r/commits/{sha}/check-runs", get(list_checks))
                .route("/repos/o/r/pulls/1/merge", put(merge_pull))
                .with_state(fake.clone());
            let server = tokio::spawn(async move {
                axum::serve(listener, router).await.expect("stub server");
            });

            let fake_msb = temporary.path().join("msb");
            write_executable(&fake_msb, FAKE_MSB_SCRIPT);
            let engine = Arc::new(
                Engine::new(
                    state_dir,
                    Arc::new(Mutex::new(connection)),
                    fake_msb.to_str().expect("fake msb path").to_owned(),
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
                comments: fake.comments,
                issue_comments: fake.issue_comments,
                issue_comment_failure: fake.issue_comment_failure,
                checks: fake.checks,
                review_error: fake.review_error,
                pull_search_failure: fake.pull_search_failure,
                merge_5xx: fake.merge_5xx,
                merge_5xx_after_success: fake.merge_5xx_after_success,
                creates: fake.creates,
                create_race: fake.create_race,
                updates: fake.updates,
                merges: fake.merges,
                hold_pull_search: fake.hold_pull_search,
                pull_search_started: fake.pull_search_started,
                pull_search_release: fake.pull_search_release,
                hold_pull_observation: fake.hold_pull_observation,
                pull_observation_started: fake.pull_observation_started,
                hold_merge_response: fake.hold_merge_response,
                merge_response_started: fake.merge_response_started,
                merge_response_release: fake.merge_response_release,
                merge_without_sha: fake.merge_without_sha,
                observed_merge_commit: fake.observed_merge_commit,
                merge_moves_head_to: fake.merge_moves_head_to,
                merge_conflict: fake.merge_conflict,
                merge_not_mergeable: fake.merge_not_mergeable,
                runtime: Arc::new(runtime),
                task_id: task.id,
                candidate,
                repository_path,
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

    fn title_task(acceptance: Vec<String>, candidate: Option<String>) -> store::Task {
        store::Task {
            id: 1,
            repository_id: 1,
            base_sha: "1".repeat(40),
            title: None,
            instructions: None,
            acceptance,
            acceptance_checks: Vec::new(),
            status: TaskStatus::Checked,
            candidate_sha: candidate,
            published_sha: None,
            pr_number: None,
            pr_url: None,
            branch: None,
            delivery: None,
            delivery_pending: true,
            authorization: TaskAuthorization { merge: false },
            failure: None,
        }
    }

    #[tokio::test]
    async fn long_acceptance_titles_fit_github_but_bodies_keep_full_acceptance() {
        let long = "a".repeat(300);
        let task = title_task(vec![long.clone()], Some("2".repeat(40)));
        let title = pull_request_title(&task, "")
            .await
            .expect("generated title");
        assert_eq!(title.chars().count(), 256, "{title}");
        assert!(title.ends_with('…'));
        assert!(pull_request_body(&task, &[]).contains(&long));
    }

    #[tokio::test]
    async fn long_commit_subject_titles_fit_github() {
        let temporary = TempDir::new().expect("temp");
        let repository = temporary.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository");
        git(&repository, &["init", "-q"]);
        std::fs::write(repository.join("README.md"), "title\n").expect("file");
        git(&repository, &["add", "."]);
        let subject = "subject".repeat(50);
        git(
            &repository,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                &subject,
            ],
        );
        let candidate = git(&repository, &["rev-parse", "HEAD"]);
        let task = title_task(Vec::new(), Some(candidate));
        let title = pull_request_title(&task, repository.to_str().expect("path"))
            .await
            .expect("generated title");
        assert_eq!(title.chars().count(), 256, "{title}");
        assert!(title.ends_with('…'));
    }

    #[tokio::test]
    async fn awaiting_delivery_allows_engine_prepare_for_another_task() {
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
        fixture
            .runtime
            .engine
            .prepare(second.id)
            .await
            .expect("an independent queued Task may start while a PR awaits review");
    }

    #[tokio::test]
    async fn verified_delivery_does_not_require_commit_author_settings() {
        let fixture = Fixture::new(false).await;
        fixture
            .runtime
            .engine
            .with(|connection| {
                let task = store::get_task(connection, fixture.task_id)?;
                store::update_repository(
                    connection,
                    task.repository_id,
                    &store::RepositoryUpdate {
                        author_name: Some(None),
                        author_email: Some(None),
                        ..store::RepositoryUpdate::default()
                    },
                )
            })
            .expect("clear author");
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("verified publish");
        assert_eq!(fixture.remote.lock().expect("pulls").len(), 1);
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
        fn edit_pull_metadata(&self) {
            let mut pulls = self.remote.lock().expect("pulls");
            pulls[0]["title"] = json!("Edited pull request title");
            pulls[0]["body"] =
                json!("## Review notes\n\n- [x] Keep [this link](https://example.invalid)");
        }

        fn assert_pull_metadata_preserved(&self) {
            assert!(self.updates.lock().expect("updates").is_empty());
            let pulls = self.remote.lock().expect("pulls");
            assert_eq!(pulls[0]["title"], "Edited pull request title");
            assert_eq!(
                pulls[0]["body"],
                "## Review notes\n\n- [x] Keep [this link](https://example.invalid)"
            );
        }

        fn assert_republish_comment(&self, sha: &str, check: &str) {
            let comments = self.issue_comments.lock().expect("issue comments");
            assert_eq!(comments.len(), 1);
            let body = comments[0]["body"].as_str().expect("body");
            assert!(body.contains(&format!("frozen SHA `{sha}`")), "{body}");
            assert!(body.contains(check), "{body}");
        }

        fn assert_no_issue_comments(&self) {
            let comments = self.issue_comments.lock().expect("issue comments");
            assert!(comments.is_empty(), "{comments:?}");
        }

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

        fn record_verified_follow_up(&self, candidate: &str) {
            self.runtime
                .engine
                .with(|connection| {
                    let task = store::get_task(connection, self.task_id)?;
                    let job = store::start_manual_code_job(
                        connection,
                        task.id,
                        task.candidate_sha.as_deref().expect("verified seed"),
                        &store::ManualRun::Feedback {
                            feedback: "verify the updated candidate".to_owned(),
                        },
                        None,
                        "test",
                    )?;
                    record_code_job_candidate(connection, job.id, candidate)?;
                    let job = finish_code_job(
                        connection,
                        job.id,
                        CodeJobStatus::Succeeded,
                        Some(candidate),
                        &[],
                        None,
                        false,
                    )?;
                    assert_eq!(job.status, CodeJobStatus::Succeeded);
                    Ok(())
                })
                .expect("verified follow-up candidate");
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

        fn comment(&self, review_id: i64, state: &str, body: &str) {
            *self.reviews.lock().expect("reviews") = vec![json!({
                "id": review_id,
                "commit_id": self.candidate,
                "state": state,
                "body": body,
                "submitted_at": "2026-01-02T03:04:05Z",
                "user": { "login": "compte-rendu" },
            })];
            *self.checks.lock().expect("checks") = vec![json!({
                "id": 10,
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success",
            })];
        }

        fn attach_to_campaign(&self) -> i64 {
            self.runtime
                .engine
                .with(|connection| {
                    let task = store::get_task(connection, self.task_id)?;
                    let campaign = store::publish_campaign(
                        connection,
                        &store::NewCampaign {
                            repository_id: task.repository_id,
                            anchor_sha: task.base_sha.clone(),
                            goal: "exercise delivery ownership".to_owned(),
                            proposals: vec![store::NewCampaignTask {
                                key: "only".to_owned(),
                                repository_id: task.repository_id,
                                base_sha: task.base_sha.clone(),
                                acceptance: Vec::new(),
                                authorization: TaskAuthorization { merge: true },
                                dependencies: Vec::new(),
                                resolves: None,
                                title: None,
                                instructions: None,
                                acceptance_checks: Vec::new(),
                            }],
                        },
                    )?;
                    connection.execute(
                        "UPDATE campaign_tasks SET task_id = ?1 WHERE campaign_id = ?2",
                        rusqlite::params![task.id, campaign.id],
                    )?;
                    Ok(campaign.id)
                })
                .expect("campaign")
        }

        fn configure_wake(&self, command: Option<String>) {
            self.runtime
                .engine
                .with(|connection| {
                    let task = store::get_task(connection, self.task_id)?;
                    store::update_repository(
                        connection,
                        task.repository_id,
                        &store::RepositoryUpdate {
                            wake_command: Some(command),
                            ..store::RepositoryUpdate::default()
                        },
                    )?;
                    Ok::<(), crate::error::Error>(())
                })
                .expect("wake command");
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
        {
            let pulls = fixture.remote.lock().expect("pulls");
            assert_eq!(pulls[0]["title"], "Verify publication");
            let body = pulls[0]["body"].as_str().expect("body");
            for expected in [
                "## Instructions\n\nKeep the proposed change reviewable.",
                "## Acceptance\n\n- [ ] The candidate passes local checks.",
                &format!("Frozen SHA: `{}`", fixture.candidate),
                "## Local verification\n\n- passed project check `project`: `true`",
            ] {
                assert!(body.contains(expected), "{body}");
            }
        }
        fixture.assert_no_issue_comments();
        fixture.edit_pull_metadata();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("retry publish");
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.remote.lock().expect("pulls").len(), 1);
        fixture.assert_pull_metadata_preserved();
        fixture.assert_no_issue_comments();
        let branch = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task")
            .branch
            .expect("branch");
        assert!(branch.starts_with("usine/"));
        assert!(branch.ends_with(&format!("/task-{}", fixture.task_id)));
        let parts = branch.split('/').collect::<Vec<_>>();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "usine");
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2], format!("task-{}", fixture.task_id));
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            fixture.candidate
        );
    }

    #[tokio::test]
    async fn publish_recovers_from_a_create_race_without_editing_the_existing_pull_request() {
        let fixture = Fixture::new(false).await;
        fixture.create_race.store(true, Ordering::SeqCst);
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("publish through the create race");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");

        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);
        assert!(fixture.updates.lock().expect("updates").is_empty());
        fixture.assert_no_issue_comments();
        let pulls = fixture.remote.lock().expect("pulls");
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0]["title"], "Concurrent PR");
        assert_eq!(pulls[0]["body"], "## Concurrent edits\n\n- [x] Keep this");
        assert_eq!(task.pr_number, Some(1));
        assert_eq!(
            task.published_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );
    }

    #[tokio::test]
    async fn transient_publication_failures_retry_the_same_branch_and_pull_request() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("initial publish");
        let branch = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task")
            .branch
            .expect("branch");

        std::fs::write(fixture.repository_path.join("README.md"), "retried\n")
            .expect("retried file");
        git(&fixture.repository_path, &["add", "."]);
        git(
            &fixture.repository_path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "retried repair",
            ],
        );
        let repaired = git(&fixture.repository_path, &["rev-parse", "HEAD"]);
        fixture.record_verified_follow_up(&repaired);

        fixture.pull_search_failure.store(true, Ordering::SeqCst);
        let error = fixture
            .runtime
            .publish(fixture.task_id, &repaired, &control)
            .await
            .expect_err("the pull lookup is transiently unavailable");
        assert!(error.is_transient(), "{error}");
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            repaired,
            "the failed attempt still pushed the exact candidate"
        );
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert_eq!(
            task.published_sha.as_deref(),
            Some(fixture.candidate.as_str()),
            "a transient lookup must not record or fail an incomplete publication"
        );

        // The real push moved the open PR head even though the lookup failed
        // before `published_sha` advanced. A poll must not turn that pending
        // verified candidate into a divergence.
        fixture.remote.lock().expect("pulls")[0]["head"]["sha"] = json!(repaired);
        fixture
            .runtime
            .observe_all()
            .await
            .expect("poll the advanced pull request head");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert_eq!(
            task.published_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );
        let snapshot = fixture
            .runtime
            .engine
            .with(|connection| store::reconciliation_snapshots(connection))
            .expect("snapshots")
            .into_iter()
            .find(|snapshot| snapshot.repository_id == 1)
            .expect("repository snapshot");
        assert_eq!(
            snapshot
                .delivery_task()
                .expect("delivery task")
                .pr
                .as_ref()
                .expect("pull request")
                .head_sha,
            repaired,
            "the poll must record the head already advanced by the push"
        );
        assert_eq!(
            crate::reconcile::decide(&snapshot),
            crate::reconcile::Decision::StartPublishJob {
                task_id: fixture.task_id,
                expected_sha: repaired.clone(),
            },
            "reconciliation must retry the unrecorded publication instead of failing the Task"
        );

        fixture.issue_comment_failure.store(true, Ordering::SeqCst);
        let error = fixture
            .runtime
            .publish(fixture.task_id, &repaired, &control)
            .await
            .expect_err("the issue comment endpoint is transiently unavailable");
        assert!(error.is_transient(), "{error}");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert_eq!(
            task.published_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );

        fixture
            .runtime
            .publish(fixture.task_id, &repaired, &control)
            .await
            .expect("the retry converges on the same branch and pull request");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.published_sha.as_deref(), Some(repaired.as_str()));
        assert_eq!(task.pr_number, Some(1));
        assert_eq!(task.branch.as_deref(), Some(branch.as_str()));
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);
        fixture.assert_republish_comment(&repaired, "No local check evidence was recorded.");
        assert_eq!(fixture.remote.lock().expect("pulls").len(), 1);
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            repaired
        );
    }

    #[tokio::test]
    async fn a_non_fast_forward_publication_still_fails_the_task() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        let branch = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task")
            .branch
            .expect("branch");

        let divergent = TempDir::new().expect("divergent repository");
        let repository = divergent.path().join("repository");
        std::fs::create_dir_all(&repository).expect("repository directory");
        git(&repository, &["init", "-q", "-b", "main"]);
        std::fs::write(repository.join("README.md"), "diverged\n").expect("file");
        git(&repository, &["add", "."]);
        git(
            &repository,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "diverged",
            ],
        );
        git(
            &repository,
            &[
                "push",
                fixture.remote_path.to_str().expect("remote path"),
                &format!("HEAD:refs/heads/{branch}"),
            ],
        );

        let error = fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect_err("a non-fast-forward push is terminal");
        assert!(matches!(error, crate::error::Error::Conflict(_)), "{error}");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(!task.delivery_pending);
    }

    #[tokio::test]
    async fn merge_sends_the_configured_method_and_records_the_integrated_commit() {
        for (method, wire) in [
            (crate::store::MergeMethod::Merge, "merge"),
            (crate::store::MergeMethod::Squash, "squash"),
            (crate::store::MergeMethod::Rebase, "rebase"),
        ] {
            let fixture = Fixture::with_merge_method(true, method).await;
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
            assert_eq!(merges[0]["merge_method"], wire);
            drop(merges);
            let task = fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task");
            assert_eq!(task.status, TaskStatus::Merged);
            let (state, merged, merge_commit_sha) = fixture
                .runtime
                .engine
                .with(|connection| {
                    Ok(connection.query_row(
                        "SELECT state, merged, merge_commit_sha FROM pull_requests \
                         WHERE task_id = ?1",
                        [fixture.task_id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, bool>(1)?,
                                row.get::<_, Option<String>>(2)?,
                            ))
                        },
                    )?)
                })
                .expect("merged pull request fact");
            assert_eq!(state, "closed");
            assert!(merged, "the owning merge transition closes the PR fact");
            assert_eq!(
                merge_commit_sha.as_deref(),
                Some(fixture.candidate.as_str()),
                "the response SHA is the integrated commit for dependency release"
            );
        }
    }

    #[tokio::test]
    async fn auto_rebase_preserves_merge_and_rejection_classification_without_sync_jobs() {
        use tokio::time::{Duration, sleep, timeout};

        for (mergeability, rejection, failure) in [
            ("behind", None, None),
            ("dirty", None, Some("merge_method: rebase")),
            (
                "behind",
                Some(StatusCode::METHOD_NOT_ALLOWED),
                Some("merge_method: rebase"),
            ),
            (
                "behind",
                Some(StatusCode::CONFLICT),
                Some("merge_method: rebase"),
            ),
            (
                "clean",
                Some(StatusCode::METHOD_NOT_ALLOWED),
                Some("405 Method Not Allowed"),
            ),
        ] {
            let fixture = Fixture::with_merge_method(true, store::MergeMethod::Rebase).await;
            let engine = &fixture.runtime.engine;
            let vm_launch = fixture._temporary.path().join("unexpected-vm-launch");
            write_executable(
                &fixture._temporary.path().join("msb"),
                "#!/bin/sh\n[ \"$1\" != run ] || touch \"${0%/*}/unexpected-vm-launch\"\n",
            );
            fixture
                .runtime
                .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
                .await
                .expect("publish");
            let base = advance_main(&fixture, mergeability == "dirty");
            {
                let mut pulls = fixture.remote.lock().unwrap();
                pulls[0]["base"]["sha"] = json!(base);
                pulls[0]["mergeable_state"] = json!(mergeability);
            }
            fixture.approve();
            fixture.merge_not_mergeable.store(
                rejection == Some(StatusCode::METHOD_NOT_ALLOWED),
                Ordering::SeqCst,
            );
            fixture
                .merge_conflict
                .store(rejection == Some(StatusCode::CONFLICT), Ordering::SeqCst);
            fixture
                .runtime
                .observe_all()
                .await
                .expect("observe approval");

            let coordinator = Arc::new(crate::coordinator::Coordinator::with_delivery(
                Arc::clone(engine),
                2,
                Arc::clone(&fixture.runtime),
            ));
            coordinator.start();
            let task = timeout(Duration::from_secs(5), async {
                loop {
                    let task = engine
                        .with(|connection| store::get_task(connection, fixture.task_id))
                        .unwrap();
                    if task.status.is_terminal() {
                        break task;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("automatic delivery settles");
            coordinator.shutdown().await;

            assert_eq!(
                task.candidate_sha.as_deref(),
                Some(fixture.candidate.as_str())
            );
            assert!(!task.delivery_pending);
            if let Some(failure) = failure {
                assert_eq!(task.status, TaskStatus::Failed);
                let recorded = task.failure.as_deref().expect("Task failure");
                assert!(recorded.contains(failure), "{recorded}");
                if failure == "merge_method: rebase" {
                    assert!(
                        recorded.contains("fresh Task from the updated target branch"),
                        "{recorded}"
                    );
                }
            } else {
                assert_eq!(task.status, TaskStatus::Merged);
            }
            let merges = fixture.merges.lock().unwrap();
            assert_eq!(merges.len(), usize::from(mergeability != "dirty"));
            if let Some(merge) = merges.first() {
                assert_eq!(merge["merge_method"], "rebase");
                assert_eq!(merge["sha"], fixture.candidate);
            }
            let (jobs, recorded_sync_requests) = engine
                .with(|connection| {
                    let jobs = store::list_code_jobs(connection, Some(fixture.task_id))?;
                    let recorded_sync_requests: usize = connection.query_row(
                    "SELECT COUNT(*) FROM delivery_jobs WHERE task_id = ?1 AND sync_base_sha = ?2",
                    rusqlite::params![fixture.task_id, base],
                    |row| row.get(0),
                )?;
                    Ok((jobs, recorded_sync_requests))
                })
                .unwrap();
            assert_eq!(
                recorded_sync_requests,
                usize::from(mergeability == "behind" && rejection.is_some())
            );
            assert_eq!(jobs.len(), 1, "only the initial verification exists");
            assert!(!vm_launch.exists(), "auto must launch zero sync VMs");
            assert_eq!(
                git(
                    &fixture.remote_path,
                    &["rev-parse", &format!("refs/heads/{}", task.branch.unwrap())]
                ),
                fixture.candidate,
                "auto must push no sync commit"
            );
        }
    }

    #[tokio::test]
    async fn a_base_conflict_requests_synchronization_without_failing_the_task() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let base_sha = fixture.remote.lock().expect("pulls")[0]["base"]["sha"]
            .as_str()
            .expect("base sha")
            .to_owned();

        fixture.merge_conflict.store(true, Ordering::SeqCst);
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("a base conflict is a recoverable synchronization event");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "a blocked merge must not kill the Task"
        );
        assert!(task.delivery_pending);
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartSyncCodeJob {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
                base_sha,
            }
        );
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_code_jobs(connection, Some(fixture.task_id)))
            .expect("code jobs");
        assert!(
            jobs.iter().all(|job| job.sync_base_sha.is_none()),
            "the merge rejection only requests synchronization; it starts no CodeJob"
        );
    }

    fn advance_main(fixture: &Fixture, conflict: bool) -> String {
        let base = git(
            &fixture.repository_path,
            &["rev-parse", &format!("{}^", fixture.candidate)],
        );
        git(
            &fixture.repository_path,
            &["checkout", "-q", "-B", "main", &base],
        );
        if conflict {
            std::fs::write(fixture.repository_path.join("README.md"), "upstream\n")
                .expect("conflicting file");
        } else {
            std::fs::write(fixture.repository_path.join("upstream.txt"), "upstream\n")
                .expect("upstream file");
        }
        git(&fixture.repository_path, &["add", "."]);
        git(
            &fixture.repository_path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "advance main",
            ],
        );
        let upstream = git(&fixture.repository_path, &["rev-parse", "HEAD"]);
        let bare = fixture.remote_path.to_str().expect("bare path");
        git(
            &fixture.repository_path,
            &["push", "-q", bare, "HEAD:refs/heads/main"],
        );
        git(
            &fixture.repository_path,
            &[
                "config",
                &format!("url.{bare}.insteadOf"),
                "https://github.com/o/r.git",
            ],
        );
        upstream
    }

    fn prepare_sync_task(fixture: &Fixture, base_sha: &str, acceptance: &str) {
        fixture
            .runtime
            .engine
            .with(|connection| {
                let checks = serde_json::to_string(&vec![store::AcceptanceCheck {
                    id: "merged".to_owned(),
                    command: acceptance.to_owned(),
                    timeout_ms: 5000,
                }])?;
                connection.execute(
                    "UPDATE tasks SET acceptance_checks = ?1 WHERE id = ?2",
                    rusqlite::params![checks, fixture.task_id],
                )?;
                connection.execute(
                    "UPDATE pull_requests SET base_sha = ?1, mergeable_state = 'dirty' \
                     WHERE task_id = ?2",
                    rusqlite::params![base_sha, fixture.task_id],
                )?;
                Ok(())
            })
            .expect("sync task facts");
    }

    fn use_fake_implementer(fixture: &Fixture) {
        let fake = fixture._temporary.path().join("opencode");
        write_executable(&fake, FAKE_OPENCODE_SCRIPT);
        fixture
            .runtime
            .engine
            .with(|connection| {
                let repository = store::get_task(connection, fixture.task_id)?.repository_id;
                store::update_repository(
                    connection,
                    repository,
                    &store::RepositoryUpdate {
                        implementer_command: Some(Some(
                            fake.to_str().expect("fake opencode").to_owned(),
                        )),
                        implementer_args: Some(Some(Vec::new())),
                        ..store::RepositoryUpdate::default()
                    },
                )?;
                Ok(())
            })
            .expect("fake implementer");
    }

    async fn run_sync_code_job(fixture: &Fixture, base_sha: &str) -> crate::store::CodeJob {
        let prepared = fixture
            .runtime
            .engine
            .prepare_request(
                fixture.task_id,
                &CodeJobRequest::Sync {
                    candidate_sha: fixture.candidate.clone(),
                    base_sha: base_sha.to_owned(),
                },
            )
            .await
            .expect("prepare sync");
        fixture
            .runtime
            .engine
            .execute(prepared, &RunControl::detached())
            .await
            .expect("execute sync")
            .job
    }

    async fn publish_sync_result(fixture: &Fixture, merged: &str) {
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartPublishJob {
                task_id: fixture.task_id,
                expected_sha: merged.to_owned(),
            },
            "the verified sync candidate must be published before another merge"
        );
        fixture
            .runtime
            .publish(fixture.task_id, merged, &RunControl::detached())
            .await
            .expect("publish synchronized candidate");
        let branch = task.branch.expect("task branch");
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            merged,
            "the merge commit must be the branch head"
        );
        let (published, head) = fixture
            .runtime
            .engine
            .with(|connection| {
                let published = store::get_task(connection, fixture.task_id)?.published_sha;
                let head: String = connection.query_row(
                    "SELECT head_sha FROM pull_requests WHERE task_id = ?1",
                    [fixture.task_id],
                    |row| row.get(0),
                )?;
                Ok((published, head))
            })
            .expect("published facts");
        assert_eq!(published.as_deref(), Some(merged));
        assert_eq!(
            head, merged,
            "the existing pull request heads the merge commit"
        );
        assert_eq!(
            fixture.creates.load(Ordering::SeqCst),
            1,
            "synchronization must reuse the existing pull request"
        );
    }

    fn assert_sync_result(
        fixture: &Fixture,
        job: &crate::store::CodeJob,
        base_sha: &str,
        acceptance: &str,
    ) -> String {
        assert_eq!(
            job.status,
            CodeJobStatus::Succeeded,
            "sync failed: {:?}",
            job.failure
        );
        let merged = job.candidate_sha.clone().expect("sync candidate");
        assert_ne!(merged, fixture.candidate);
        let parents = git(
            &fixture.repository_path,
            &["rev-list", "--parents", "-n", "1", &merged],
        )
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        assert_eq!(parents.len(), 3, "the sync must be a merge commit");
        assert!(parents.contains(&fixture.candidate));
        assert!(parents.contains(&base_sha.to_owned()));
        assert_eq!(job.checks.len(), 2, "project and acceptance evidence");
        assert!(
            job.checks
                .iter()
                .all(|check| check.status == store::CheckStatus::Passed),
            "{:?}",
            job.checks
        );
        assert_eq!(job.checks[1].id, "merged");
        assert_eq!(job.checks[1].command, acceptance);
        merged
    }

    #[tokio::test]
    async fn sync_code_job_merges_a_clean_base_verifies_and_publishes_to_the_same_pr() {
        let fixture = Fixture::new(true).await;
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("publish candidate");
        let base_sha = advance_main(&fixture, false);
        prepare_sync_task(&fixture, &base_sha, "test -f upstream.txt");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartSyncCodeJob {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
                base_sha: base_sha.clone(),
            }
        );

        let job = run_sync_code_job(&fixture, &base_sha).await;
        let merged = assert_sync_result(&fixture, &job, &base_sha, "test -f upstream.txt");
        assert_eq!(
            git(
                &fixture.repository_path,
                &["show", &format!("{merged}:upstream.txt")]
            ),
            "upstream"
        );
        publish_sync_result(&fixture, &merged).await;
    }

    #[tokio::test]
    async fn sync_code_job_resolves_conflicts_verifies_and_publishes_to_the_same_pr() {
        let fixture = Fixture::new(true).await;
        resolve_and_republish_conflicting_pr(&fixture).await;
    }

    #[tokio::test]
    async fn squash_merges_a_republished_conflict_resolution_after_fresh_approval() {
        let fixture = Fixture::with_merge_method(true, store::MergeMethod::Squash).await;
        let merged = resolve_and_republish_conflicting_pr(&fixture).await;
        for check in [
            "passed project check `project`: `true`",
            "passed acceptance check `merged`: `grep -q resolved README.md`",
        ] {
            fixture.assert_republish_comment(&merged, check);
        }

        fixture.approve();
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe old approval");
        assert_eq!(fixture.decision(), crate::reconcile::Decision::Idle);
        assert!(fixture.merges.lock().unwrap().is_empty());
        {
            let mut reviews = fixture.reviews.lock().unwrap();
            let mut fresh_approval = reviews[0].clone();
            fresh_approval["id"] = json!(10);
            fresh_approval["commit_id"] = json!(merged);
            reviews.push(fresh_approval);
        }
        fixture
            .runtime
            .merge(fixture.task_id, &merged, 1, &RunControl::detached())
            .await
            .expect("squash merge the approved synchronized head");
        let merges = fixture.merges.lock().unwrap();
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0]["merge_method"], "squash");
        assert_eq!(merges[0]["sha"], merged);
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .unwrap();
        assert_eq!(task.status, TaskStatus::Merged);
        assert_eq!(task.pr_number, Some(1));
    }

    async fn resolve_and_republish_conflicting_pr(fixture: &Fixture) -> String {
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("publish candidate");
        fixture.assert_no_issue_comments();
        fixture.edit_pull_metadata();
        let base_sha = advance_main(fixture, true);
        prepare_sync_task(fixture, &base_sha, "grep -q resolved README.md");
        use_fake_implementer(fixture);
        // A COMMENTED-only review leaves the Task awaiting a decision while
        // the pull request conflicts. Synchronization must accept that state.
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::upsert_review(
                    connection,
                    fixture.task_id,
                    &store::ReviewFact {
                        review_id: 9,
                        sha: fixture.candidate.clone(),
                        state: "COMMENTED".to_owned(),
                        author: "compte-rendu".to_owned(),
                        body: "please continue".to_owned(),
                        submitted_at: Some("2026-01-01T00:00:03Z".to_owned()),
                    },
                )?;
                connection.execute(
                    "UPDATE tasks SET status = 'awaiting_decision' WHERE id = ?1",
                    [fixture.task_id],
                )?;
                Ok(())
            })
            .expect("awaiting decision");

        let job = run_sync_code_job(fixture, &base_sha).await;
        let merged = assert_sync_result(fixture, &job, &base_sha, "grep -q resolved README.md");
        assert_eq!(
            git(
                &fixture.repository_path,
                &["show", &format!("{merged}:README.md")]
            ),
            "resolved",
            "the implementer's conflict resolution must be the verified candidate"
        );
        publish_sync_result(fixture, &merged).await;
        fixture.assert_pull_metadata_preserved();
        {
            let mut pulls = fixture.remote.lock().unwrap();
            pulls[0]["head"]["sha"] = json!(merged);
            pulls[0]["base"]["sha"] = json!(base_sha);
        }
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "the synchronized head waits for a fresh review without retrying"
        );
        merged
    }

    #[tokio::test]
    async fn manual_delivery_routes_recover_a_behind_rejection_on_the_same_pull_request() {
        let fixture = Fixture::new(true).await;
        let address = fixture.serve_manual_daemon().await;
        let client = reqwest::Client::new();
        let post = async |action: &str, body: Value| {
            let response = client
                .post(format!(
                    "http://{address}/tasks/{}/{action}",
                    fixture.task_id
                ))
                .json(&body)
                .send()
                .await
                .expect("daemon response");
            (
                response.status(),
                response.json::<Value>().await.expect("JSON reply"),
            )
        };

        let merge_refusal = async || {
            let (status, response) = post("merge", json!({})).await;
            assert_eq!(status, StatusCode::CONFLICT, "{response}");
            assert_eq!(response["error"]["code"], "conflict", "{response}");
            response["error"]["message"]
                .as_str()
                .expect("refusal message")
                .to_owned()
        };

        let (status, observed) = post("observe", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["verdict"]["kind"], "start_publish_job");
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 0);
        let (status, published) = post("publish", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{published}");
        assert_eq!(published["published_sha"], fixture.candidate);
        assert_eq!(published["pr_number"], 1);

        fixture.comment(5, "COMMENTED", "check the boundary");
        *fixture.comments.lock().expect("comments") = vec![
            json!({
                "id": 8,
                "pull_request_review_id": 5,
                "commit_id": fixture.candidate,
                "user": { "login": "compte-rendu" },
                "path": "README.md",
                "line": 1,
                "body": "this line needs a look",
            }),
            json!({
                "id": 9,
                "pull_request_review_id": 5,
                "commit_id": fixture.candidate,
                "user": { "login": "bystander" },
                "path": "README.md",
                "line": 1,
                "body": "untrusted comment",
            }),
        ];
        let (status, observed) = post("observe", json!({ "wait": true, "timeout": 2 })).await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["task"]["candidate_sha"], fixture.candidate);
        assert_eq!(observed["pr"]["number"], 1);
        assert_eq!(observed["pr"]["head_sha"], fixture.candidate);
        assert_eq!(observed["checks"][0]["run_id"], 10);
        assert_eq!(observed["check_outcome"]["status"], "passed");
        assert_eq!(observed["reviews"][0]["review_id"], 5);
        assert_eq!(observed["review_comments"].as_array().unwrap().len(), 1);
        assert_eq!(observed["review_comments"][0]["comment_id"], 8);
        assert_eq!(observed["verdict"]["kind"], "start_notify_job");
        assert_eq!(observed["timed_out"], false);
        assert_eq!(
            merge_refusal().await,
            "trusted review #5 on pull request #1 awaits a decision"
        );
        assert!(fixture.merges.lock().unwrap().is_empty());

        let (status, decision) = post(
            "decide",
            json!({
                "sha": fixture.candidate,
                "review_id": 5,
                "decision": "merge",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{decision}");
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| { store::list_notify_jobs(connection, fixture.task_id) })
                .unwrap()
                .is_empty()
        );
        fixture.comment(6, "CHANGES_REQUESTED", "revise the boundary");
        assert_eq!(
            merge_refusal().await,
            "trusted review #6 requests changes to pull request #1"
        );
        fixture.comment(5, "COMMENTED", "check the boundary");

        fixture.checks.lock().unwrap().clear();
        assert_eq!(
            merge_refusal().await,
            format!(
                "selected check compte-rendu has not reported for {}",
                fixture.candidate
            )
        );

        *fixture.checks.lock().unwrap() = vec![json!({
            "id": 10, "name": "compte-rendu", "status": "in_progress",
        })];
        assert_eq!(
            merge_refusal().await,
            "selected check compte-rendu (run #10) is in_progress"
        );
        assert!(fixture.merges.lock().unwrap().is_empty());
        fixture.comment(5, "COMMENTED", "check the boundary");

        let base_sha = advance_main(&fixture, false);
        {
            let mut pulls = fixture.remote.lock().unwrap();
            pulls[0]["head"]["sha"] = json!(base_sha);
        }
        assert_eq!(
            merge_refusal().await,
            format!(
                "pull request #1 head {base_sha} does not match verified candidate {}",
                fixture.candidate
            )
        );
        assert!(fixture.merges.lock().unwrap().is_empty());
        {
            let mut pulls = fixture.remote.lock().unwrap();
            pulls[0]["head"]["sha"] = json!(fixture.candidate);
            pulls[0]["base"]["sha"] = json!(base_sha);
            pulls[0]["mergeable_state"] = json!("dirty");
        }
        assert_eq!(
            merge_refusal().await,
            format!(
                "pull request #1 requires synchronization with base {base_sha} before merge (mergeability dirty)"
            )
        );
        assert!(fixture.merges.lock().unwrap().is_empty());
        fixture.remote.lock().unwrap()[0]["mergeable_state"] = json!("behind");

        fixture.merge_not_mergeable.store(true, Ordering::SeqCst);
        assert!(merge_refusal().await.contains("requires synchronization"));
        assert_eq!(
            merge_refusal().await,
            format!(
                "pull request #1 requires synchronization with base {base_sha} before merge (mergeability behind)"
            )
        );
        assert_eq!(fixture.merges.lock().unwrap().len(), 1);
        let (status, observed) = post("observe", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["verdict"]["kind"], "start_sync_code_job");
        assert_eq!(observed["verdict"]["base_sha"], base_sha);

        let (status, synced) = post("run", json!({ "kind": "sync" })).await;
        assert_eq!(status, StatusCode::OK, "{synced}");
        assert_eq!(synced["job"]["status"], "succeeded", "{synced}");
        let candidate = synced["task"]["candidate_sha"].as_str().unwrap();
        assert_ne!(candidate, fixture.candidate);
        fixture.edit_pull_metadata();
        let (status, republished) = post("publish", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{republished}");
        assert_eq!(republished["pr_number"], published["pr_number"]);
        assert_eq!(republished["branch"], published["branch"]);
        assert_eq!(republished["published_sha"], candidate);
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);
        fixture.assert_pull_metadata_preserved();
        fixture.assert_republish_comment(candidate, "passed project check `project`: `true`");
        let (status, retried) = post("publish", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{retried}");
        assert_eq!(retried["published_sha"], candidate);
        fixture.assert_pull_metadata_preserved();
        fixture.assert_republish_comment(candidate, "passed project check `project`: `true`");
        let branch = published["branch"].as_str().unwrap();
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            candidate
        );
        {
            let mut pulls = fixture.remote.lock().unwrap();
            pulls[0]["head"]["sha"] = json!(candidate);
            pulls[0]["mergeable_state"] = json!("clean");
        }
        assert_eq!(
            merge_refusal().await,
            format!("pull request #1 has no trusted approval or merge decision at {candidate}")
        );
        fixture.approve();
        fixture.reviews.lock().unwrap()[0]["commit_id"] = json!(candidate);
        let (status, merged) = post("merge", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{merged}");
        assert_eq!(merged["status"], "merged");
        assert_eq!(merged["pr_number"], 1);
        let merges = fixture.merges.lock().unwrap();
        assert_eq!(
            merges.len(),
            2,
            "only the behind rejection and final merge dispatched"
        );
        assert_eq!(merges[1]["sha"], candidate);
    }

    impl Fixture {
        async fn serve_manual_daemon(&self) -> std::net::SocketAddr {
            let engine = Arc::clone(&self.runtime.engine);
            let coordinator = Arc::new(crate::coordinator::Coordinator::with_delivery(
                Arc::clone(&engine),
                2,
                Arc::clone(&self.runtime),
            ));
            let router = crate::daemon::manual_test_router(
                engine,
                coordinator,
                self._temporary.path().join("state"),
            );
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("daemon listener");
            let address = listener.local_addr().expect("daemon address");
            tokio::spawn(async move { axum::serve(listener, router).await.expect("serve daemon") });
            address
        }
    }

    #[tokio::test]
    async fn manual_delivery_observe_wait_returns_permanent_github_read_errors() {
        use tokio::time::{Duration, timeout};

        let fixture = Fixture::new(false).await;
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("publish");
        let address = fixture.serve_manual_daemon().await;
        let url = format!("http://{address}/tasks/{}/observe", fixture.task_id);
        let client = reqwest::Client::new();
        for (status, options) in [
            (StatusCode::UNAUTHORIZED, json!({ "wait": true })),
            (
                StatusCode::FORBIDDEN,
                json!({ "wait": true, "timeout": 30 }),
            ),
        ] {
            *fixture.review_error.lock().unwrap() = Some(status);
            let reply = timeout(
                Duration::from_secs(3),
                client.post(&url).json(&options).send(),
            )
            .await
            .expect("permanent error should end the wait promptly")
            .expect("daemon response");
            assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body: Value = reply.json().await.expect("JSON error");
            assert_eq!(body["error"]["code"], "unavailable");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(&status.to_string())
            );
        }

        *fixture.review_error.lock().unwrap() = Some(StatusCode::INTERNAL_SERVER_ERROR);
        let reply = client.post(&url).send().await.expect("one-shot response");
        let body: Value = reply.json().await.expect("transient JSON error");
        assert_eq!(body["error"]["code"], "transient");
        let reply = timeout(
            Duration::from_secs(3),
            client
                .post(&url)
                .json(&json!({ "wait": true, "timeout": 1 }))
                .send(),
        )
        .await
        .expect("bounded wait")
        .expect("daemon response");
        assert_eq!(reply.status(), StatusCode::OK);
        let body: Value = reply
            .json()
            .await
            .expect("observation after transient error");
        assert_eq!(body["timed_out"], true);
    }

    #[tokio::test]
    async fn manual_delivery_observe_releases_an_inflight_poll_on_timeout_disconnect_and_cancel() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpStream;
        use tokio::time::{Duration, sleep, timeout};

        let fixture = Fixture::new(false).await;
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("publish");
        let address = fixture.serve_manual_daemon().await;
        let path = format!("/tasks/{}/observe", fixture.task_id);
        let url = format!("http://{address}{path}");
        let client = reqwest::Client::new();
        fixture.approve();
        let refused = client
            .post(format!("http://{address}/tasks/{}/merge", fixture.task_id))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        assert!(
            refused
                .text()
                .await
                .unwrap()
                .contains("not authorized to merge")
        );
        assert!(fixture.merges.lock().unwrap().is_empty());
        fixture.reviews.lock().unwrap().clear();
        fixture.checks.lock().unwrap().clear();

        fixture.hold_pull_observation.store(true, Ordering::SeqCst);
        let reply = timeout(
            Duration::from_secs(5),
            client
                .post(&url)
                .json(&json!({ "wait": true, "timeout": 1 }))
                .send(),
        )
        .await
        .expect("wait must bound the stalled upstream request")
        .expect("timeout response");
        assert_eq!(reply.status(), StatusCode::OK);
        let reply: Value = reply.json().await.unwrap();
        assert_eq!(reply["timed_out"], true);
        assert_eq!(reply["pr"]["number"], 1);
        timeout(
            Duration::from_secs(3),
            fixture.pull_observation_started.notified(),
        )
        .await
        .expect("first request started an observation");

        fixture.hold_pull_observation.store(true, Ordering::SeqCst);
        let mut connection = TcpStream::connect(address).await.unwrap();
        let body = r#"{"wait":true}"#;
        connection.write_all(format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ).as_bytes()).await.unwrap();
        timeout(
            Duration::from_secs(3),
            fixture.pull_observation_started.notified(),
        )
        .await
        .expect("second request holds an observation claim");
        drop(connection);
        timeout(Duration::from_secs(3), async {
            loop {
                let reply = client.post(&url).send().await.unwrap();
                if reply.status() == StatusCode::OK {
                    break;
                }
                assert_eq!(reply.status(), StatusCode::CONFLICT);
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disconnect must release the observation claim");

        fixture.hold_pull_observation.store(true, Ordering::SeqCst);
        let waiter = tokio::spawn(client.post(&url).json(&json!({ "wait": true })).send());
        timeout(
            Duration::from_secs(3),
            fixture.pull_observation_started.notified(),
        )
        .await
        .expect("third request holds an observation claim");
        let cancel = timeout(
            Duration::from_secs(3),
            client
                .post(format!("http://{address}/tasks/{}/cancel", fixture.task_id))
                .send(),
        )
        .await
        .expect("cancellation must release the observation claim")
        .unwrap();
        assert_eq!(cancel.status(), StatusCode::OK);
        let reply = timeout(Duration::from_secs(3), waiter)
            .await
            .expect("cancelled observation must return")
            .unwrap()
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let reply: Value = reply.json().await.unwrap();
        assert_eq!(reply["task"]["status"], "cancelled");
        assert_eq!(reply["timed_out"], false);
    }

    #[tokio::test]
    async fn a_generic_not_mergeable_rejection_on_a_behind_pull_request_requests_sync() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.remote.lock().expect("pulls")[0]["mergeable_state"] = json!("behind");
        let base_sha = fixture.remote.lock().expect("pulls")[0]["base"]["sha"]
            .as_str()
            .expect("base sha")
            .to_owned();
        fixture.merge_not_mergeable.store(true, Ordering::SeqCst);

        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("an observed behind rejection is recoverable");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartSyncCodeJob {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
                base_sha,
            }
        );
    }

    #[tokio::test]
    async fn a_generic_not_mergeable_rejection_is_not_mistaken_for_a_base_update() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.merge_not_mergeable.store(true, Ordering::SeqCst);

        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("a policy-style rejection stays definitive");
        assert!(matches!(error, crate::error::Error::Conflict(_)), "{error}");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        let sync_jobs: i64 = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT COUNT(*) FROM delivery_jobs \
                     WHERE task_id = ?1 AND sync_base_sha IS NOT NULL",
                    [fixture.task_id],
                    |row| row.get(0),
                )?)
            })
            .expect("sync requests");
        assert_eq!(sync_jobs, 0, "a generic rejection must not request sync");
    }

    #[tokio::test]
    async fn an_ambiguous_merge_response_uses_the_observed_integrated_commit() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let stale = "d".repeat(40);
        let observed = "e".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["merge_commit_sha"] = json!(stale);
        }
        fixture.merge_without_sha.store(true, Ordering::SeqCst);
        *fixture.observed_merge_commit.lock().expect("observed") = Some(observed.clone());

        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("ambiguous merge resolved by observation");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        let merge_commit_sha = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT merge_commit_sha FROM pull_requests WHERE task_id = ?1",
                    [fixture.task_id],
                    |row| row.get::<_, Option<String>>(0),
                )?)
            })
            .expect("merged pull request fact");
        assert_eq!(merge_commit_sha.as_deref(), Some(observed.as_str()));
    }

    #[tokio::test]
    async fn an_ambiguous_missing_integrated_commit_is_observed_until_present() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.merge_without_sha.store(true, Ordering::SeqCst);

        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("a merge without integrated evidence cannot complete");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "the unresolved merge keeps its dispatch"
        );

        let observed = "f".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["merge_commit_sha"] = json!(observed);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe integrated commit");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::ConfirmMerged {
                task_id: fixture.task_id
            }
        );
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm observed merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert_eq!(
            fixture.merges.lock().expect("merges").len(),
            1,
            "observing the missing commit must not issue another merge"
        );
    }

    #[tokio::test]
    async fn a_merged_delivery_satisfies_the_campaign_assessment() {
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
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");

        let campaign = fixture
            .runtime
            .engine
            .with(|connection| {
                let campaign = store::publish_campaign(
                    connection,
                    &store::NewCampaign {
                        repository_id: task.repository_id,
                        anchor_sha: task.base_sha.clone(),
                        goal: "accept an actually merged delivery".to_owned(),
                        proposals: vec![store::NewCampaignTask {
                            key: "only".to_owned(),
                            repository_id: task.repository_id,
                            base_sha: task.base_sha.clone(),
                            acceptance: Vec::new(),
                            authorization: TaskAuthorization { merge: true },
                            dependencies: Vec::new(),
                            resolves: None,
                            title: None,
                            instructions: None,
                            acceptance_checks: Vec::new(),
                        }],
                    },
                )?;
                connection.execute(
                    "UPDATE campaign_tasks SET task_id = ?1 WHERE campaign_id = ?2",
                    rusqlite::params![task.id, campaign.id],
                )?;
                store::get_campaign(connection, campaign.id)
            })
            .expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the merged frontier must request an assessment");
        };
        let job = fixture
            .runtime
            .engine
            .with(|connection| store::start_campaign_notify_job(connection, campaign.id, &trigger))
            .expect("notify")
            .expect("assessment wakeup");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::finish_campaign_notify_job(
                    connection,
                    job.id,
                    CodeJobStatus::Succeeded,
                    None,
                )
            })
            .expect("wakeup succeeded");
        let campaign = fixture
            .runtime
            .engine
            .with(|connection| {
                store::record_campaign_assessment(
                    connection,
                    campaign.id,
                    Some(&trigger),
                    store::CampaignVerdict::Satisfied,
                    "the actual merge is exact evidence",
                )
            })
            .expect("campaign assessment");
        assert_eq!(campaign.status, store::CampaignStatus::Accepted);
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
    async fn a_dirty_review_only_pull_request_finishes_reviewed_without_sync() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.remote.lock().expect("pulls")[0]["mergeable_state"] = json!("dirty");

        fixture
            .runtime
            .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("a review-only Task finishes at its approved verified head");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        assert_eq!(
            task.candidate_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_code_jobs(connection, Some(fixture.task_id)))
            .expect("code jobs");
        assert!(
            jobs.iter().all(|job| job.sync_base_sha.is_none()),
            "a review-only Task must not start a sync CodeJob"
        );
        let sync_requests: i64 = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT COUNT(*) FROM delivery_jobs \
                     WHERE task_id = ?1 AND sync_base_sha IS NOT NULL",
                    [fixture.task_id],
                    |row| row.get(0),
                )?)
            })
            .expect("sync requests");
        assert_eq!(sync_requests, 0);
    }

    #[tokio::test]
    async fn a_matching_human_merge_after_reviewed_pr_is_observed_and_recorded() {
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
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["merge_commit_sha"] = json!(fixture.candidate);
        }

        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe human merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Merged,
            "the human merge must be recorded after reviewed_pr"
        );
        let merge_commit_sha = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT merge_commit_sha FROM pull_requests WHERE task_id = ?1",
                    [fixture.task_id],
                    |row| row.get::<_, Option<String>>(0),
                )?)
            })
            .expect("merged pull request fact");
        assert_eq!(
            merge_commit_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );
        assert!(
            fixture.merges.lock().expect("merges").is_empty(),
            "observing a human merge must not dispatch another merge"
        );
    }

    #[tokio::test]
    async fn a_closed_unmerged_reviewed_pr_is_recorded_and_not_polled_again() {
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
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["state"] = json!("closed");
            pull["merged"] = json!(false);
        }

        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe closure");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        let observations = fixture
            .runtime
            .engine
            .with(|connection| store::delivery_observations(connection))
            .expect("observations");
        assert!(
            observations.is_empty(),
            "a closed unmerged reviewed PR must leave the observation set"
        );
    }

    #[tokio::test]
    async fn a_reviewed_pr_merged_at_another_head_is_recorded_and_not_polled_again() {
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
        let other_head = "b".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["merge_commit_sha"] = json!("c".repeat(40));
            pull["head"]["sha"] = json!(other_head);
        }

        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe mismatched merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        let observations = fixture
            .runtime
            .engine
            .with(|connection| store::delivery_observations(connection))
            .expect("observations");
        assert!(
            observations.is_empty(),
            "a mismatched reviewed PR merge must leave the observation set"
        );
    }

    #[tokio::test]
    async fn a_reviewed_pr_waits_for_a_late_integrated_commit() {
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
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
        }

        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe merge without integrated commit");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        let observations = fixture
            .runtime
            .engine
            .with(|connection| store::delivery_observations(connection))
            .expect("observations");
        assert_eq!(
            observations.len(),
            1,
            "the exact matching merge stays observed until its commit arrives"
        );

        let observed = "e".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["merge_commit_sha"] = json!(observed);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe integrated commit");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        let merge_commit_sha = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT merge_commit_sha FROM pull_requests WHERE task_id = ?1",
                    [fixture.task_id],
                    |row| row.get::<_, Option<String>>(0),
                )?)
            })
            .expect("merged pull request fact");
        assert_eq!(merge_commit_sha.as_deref(), Some(observed.as_str()));
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn a_moved_open_reviewed_pr_stays_observed_until_the_candidate_merges() {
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
        let other_head = "b".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["head"]["sha"] = json!(other_head);
        }

        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe moved open head");
        let observations = fixture
            .runtime
            .engine
            .with(|connection| store::delivery_observations(connection))
            .expect("observations");
        assert_eq!(
            observations.len(),
            1,
            "an open reviewed PR can still return to the candidate"
        );

        let observed = "e".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            let pull = pulls.first_mut().expect("published pull request");
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["head"]["sha"] = json!(fixture.candidate);
            pull["merge_commit_sha"] = json!(observed);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe restored candidate merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn a_merged_reviewed_pr_on_the_wrong_base_or_head_ref_stops_polling() {
        for wrong in ["base", "head_ref"] {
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
            {
                let mut pulls = fixture.remote.lock().expect("pulls");
                let pull = pulls.first_mut().expect("published pull request");
                pull["state"] = json!("closed");
                pull["merged"] = json!(true);
                pull["merge_commit_sha"] = json!("c".repeat(40));
                if wrong == "base" {
                    pull["base"]["ref"] = json!("other");
                } else {
                    pull["head"]["ref"] = json!("other");
                }
            }

            fixture
                .runtime
                .observe_all()
                .await
                .expect("observe wrong delivery target");

            let task = fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task");
            assert_eq!(task.status, TaskStatus::ReviewedPr);
            let observations = fixture
                .runtime
                .engine
                .with(|connection| store::delivery_observations(connection))
                .expect("observations");
            assert!(
                observations.is_empty(),
                "a merge on the wrong {wrong} cannot satisfy delivery"
            );
        }
    }

    #[tokio::test]
    async fn ambiguous_open_merge_preserves_dispatch_until_late_observation() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.merge_5xx.store(true, Ordering::SeqCst);
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("unobserved merge outcome must defer");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "an ambiguous merge keeps its dispatch for observation"
        );
        let error = fixture
            .runtime
            .engine
            .with(|connection| store::cancel_task(connection, fixture.task_id))
            .expect_err("dispatched ambiguous merge cannot be cancelled");
        assert!(matches!(error, crate::error::Error::Conflict(_)));
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("another merge must wait for observation");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        let address = fixture.serve_manual_daemon().await;
        let response = reqwest::Client::new()
            .post(format!("http://{address}/tasks/{}/merge", fixture.task_id))
            .send()
            .await
            .expect("merge response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let refusal = response.json::<Value>().await.expect("pending merge");
        assert_eq!(refusal["error"]["code"], "busy");
        assert_eq!(
            refusal["error"]["message"],
            format!(
                "a dispatched merge for task {} is awaiting its outcome",
                fixture.task_id
            )
        );
        assert_eq!(fixture.merges.lock().expect("merges").len(), 1);

        fixture.merge_5xx.store(false, Ordering::SeqCst);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
        }
        fixture.runtime.observe_all().await.expect("observe merge");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::ConfirmMerged {
                task_id: fixture.task_id
            }
        );
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm late merge");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert!(
            !fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "verified merge clears the dispatch"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_merge_owns_a_head_write_before_its_immediate_observation() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let moved = "d".repeat(40);
        *fixture
            .merge_moves_head_to
            .lock()
            .expect("moved merge head") = Some(moved.clone());
        fixture.merge_5xx.store(true, Ordering::SeqCst);
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("ambiguous merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        let recorded_head = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT head_sha FROM pull_requests WHERE task_id = ?1",
                    [fixture.task_id],
                    |row| row.get::<_, String>(0),
                )?)
            })
            .expect("recorded pull request");
        assert_eq!(
            recorded_head, moved,
            "the immediate ambiguous response observation records the moved head"
        );
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "a recorded moved head cannot fail or compete with the dispatch"
        );
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch")
        );

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["head"]["sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe restored head");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "the restored open head still waits for the dispatched merge"
        );

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe matching merge");
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm matching merge");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert_eq!(
            fixture.merges.lock().expect("merges").len(),
            1,
            "the immediate moved-head write must not repeat the merge"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_merge_keeps_its_claim_across_a_moved_and_restored_head() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.merge_5xx.store(true, Ordering::SeqCst);
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("ambiguous merge");
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "the ambiguous merge starts out uncertain"
        );

        let moved = "d".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["head"]["sha"] = json!(moved);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe moved head");
        fixture
            .runtime
            .recover_interrupted_jobs(true)
            .await
            .expect("recover moved head");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "a temporary head mismatch cannot revoke the outstanding merge"
        );
        assert!(task.delivery_pending);
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "the moved head keeps the durable merge dispatch"
        );
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "ordinary reconciliation waits while the dispatched merge is open"
        );
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("a moved head cannot dispatch another merge");
        assert!(
            matches!(error, crate::error::Error::Busy(_)),
            "unexpected error: {error}"
        );
        assert_eq!(fixture.merges.lock().expect("merges").len(), 1);

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["head"]["sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe restored head");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "the restored head still owns the dispatched merge outcome"
        );
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "a restored open head still waits for a definitive merge"
        );

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe matching merge");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::ConfirmMerged {
                task_id: fixture.task_id
            }
        );
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm restored merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert!(
            !fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch")
        );
        assert_eq!(
            fixture.merges.lock().expect("merges").len(),
            1,
            "moved, restored, and observed heads must not repeat the merge"
        );
    }

    #[tokio::test]
    async fn a_review_before_merge_settlement_cannot_start_competing_work() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.merge_5xx.store(true, Ordering::SeqCst);
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("ambiguous merge");

        fixture.comment(2, "CHANGES_REQUESTED", "please change this before merging");
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe the later review");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "a new review cannot start repair while the merge is dispatched"
        );
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_code_jobs(connection, Some(fixture.task_id)))
            .expect("code jobs");
        assert!(
            jobs.iter().all(|job| job.repair_review_id.is_none()),
            "no repair may start before the dispatched merge settles"
        );

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe matching merge");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::ConfirmMerged {
                task_id: fixture.task_id
            }
        );
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm matching merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert_eq!(
            fixture.merges.lock().expect("merges").len(),
            1,
            "the review must not cause a second merge"
        );
    }

    #[tokio::test]
    async fn recovery_does_not_apply_an_older_merge_job_to_the_current_candidate() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let older = "d".repeat(40);
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &older,
                    Some(1),
                )
            })
            .expect("older merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["head"]["sha"] = json!(older);
            pulls[0]["merge_commit_sha"] = json!(older);
        }

        fixture
            .runtime
            .recover_interrupted_jobs(true)
            .await
            .expect("recover older merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "an older candidate's merge cannot settle the current candidate"
        );
        assert!(task.delivery_pending);
        let job = fixture
            .runtime
            .engine
            .with(|connection| store::get_delivery_job(connection, job.id))
            .expect("job");
        assert_eq!(job.status, CodeJobStatus::Succeeded);
        assert!(
            !job.dispatched,
            "the older job releases its own dispatch without the Task"
        );
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn abandonment_during_pull_request_search_prevents_creation() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let campaign = fixture
            .runtime
            .engine
            .with(|connection| {
                let campaign = store::publish_campaign(
                    connection,
                    &store::NewCampaign {
                        repository_id: task.repository_id,
                        anchor_sha: task.base_sha.clone(),
                        goal: "abandon during publication".to_owned(),
                        proposals: vec![store::NewCampaignTask {
                            key: "only".to_owned(),
                            repository_id: task.repository_id,
                            base_sha: task.base_sha.clone(),
                            acceptance: Vec::new(),
                            authorization: TaskAuthorization { merge: false },
                            dependencies: Vec::new(),
                            resolves: None,
                            title: None,
                            instructions: None,
                            acceptance_checks: Vec::new(),
                        }],
                    },
                )?;
                connection.execute(
                    "UPDATE campaign_tasks SET task_id = ?1 WHERE campaign_id = ?2",
                    rusqlite::params![task.id, campaign.id],
                )?;
                Ok(campaign)
            })
            .expect("campaign");

        fixture.hold_pull_search.store(true, Ordering::SeqCst);
        let publish = fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control);
        tokio::pin!(publish);
        tokio::select! {
            result = &mut publish => {
                panic!("publication finished before the remote pull request search: {result:?}")
            }
            _ = fixture.pull_search_started.notified() => {}
        }

        fixture
            .runtime
            .engine
            .with(|connection| store::abandon_campaign(connection, campaign.id))
            .expect("abandon campaign");
        fixture.pull_search_release.notify_one();
        let error = publish
            .await
            .expect_err("abandoned publication must stop")
            .to_string();
        assert!(error.contains("abandoned"), "{error}");
        assert_eq!(
            fixture.creates.load(Ordering::SeqCst),
            0,
            "abandonment must prevent creating a pull request"
        );
        assert!(
            fixture.remote.lock().expect("pulls").is_empty(),
            "no pull request may be recorded after abandonment"
        );
        assert_eq!(
            fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task")
                .status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn a_commented_review_cannot_start_a_wakeup_while_the_merge_is_dispatched() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture.merge_5xx.store(true, Ordering::SeqCst);
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("ambiguous merge");
        fixture.comment(1, "COMMENTED", "please review this boundary");
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe commented");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::Idle,
            "a review cannot start a wakeup while the merge is dispatched"
        );

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        let notifications = fixture
            .runtime
            .engine
            .with(|connection| store::list_notify_jobs(connection, task.id))
            .expect("notify jobs");
        assert!(
            notifications.is_empty(),
            "no wakeup may start before the dispatched merge settles"
        );
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch")
        );
    }

    #[tokio::test]
    async fn known_merge_rejection_after_abandonment_settles_and_releases_ownership() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let campaign_id = fixture.attach_to_campaign();
        fixture.hold_merge_response.store(true, Ordering::SeqCst);
        let merge = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control);
        tokio::pin!(merge);
        tokio::select! {
            result = &mut merge => panic!("merge ended before its response: {result:?}"),
            _ = fixture.merge_response_started.notified() => {}
        }

        fixture
            .runtime
            .engine
            .with(|connection| store::abandon_campaign(connection, campaign_id))
            .expect("abandon campaign");
        control.cancel.cancel();
        fixture.merge_response_release.notify_one();
        let error = merge
            .await
            .expect_err("known merge rejection must fail")
            .to_string();
        assert!(error.contains("409"), "{error}");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(!task.delivery_pending);
        assert!(
            !fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch")
        );
    }

    #[tokio::test]
    async fn restart_settles_a_known_rejection_left_before_task_settlement() {
        for dispatch_already_cleared in [false, true] {
            let fixture = Fixture::new(true).await;
            let control = RunControl::detached();
            fixture
                .runtime
                .publish(fixture.task_id, &fixture.candidate, &control)
                .await
                .expect("publish");
            fixture.approve();
            let campaign_id = fixture.attach_to_campaign();
            let task = fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task");
            let job = fixture
                .runtime
                .engine
                .with(|connection| {
                    store::start_delivery_job(
                        connection,
                        task.repository_id,
                        task.id,
                        crate::store::DeliveryJobKind::Merge,
                        &fixture.candidate,
                        Some(1),
                    )
                })
                .expect("merge job");
            fixture
                .runtime
                .engine
                .with(|connection| store::dispatch_delivery_job(connection, job.id))
                .expect("dispatch");
            fixture
                .runtime
                .engine
                .with(|connection| store::abandon_campaign(connection, campaign_id))
                .expect("abandon campaign");

            // Reproduce the prior daemon's crash after the job settlement,
            // with or without the dispatch marker already cleared.
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::finish_delivery_job(
                        connection,
                        job.id,
                        CodeJobStatus::Failed,
                        Some("merge rejected"),
                    )?;
                    if dispatch_already_cleared {
                        store::clear_task_dispatches(connection, task.id)?;
                    }
                    Ok::<(), crate::error::Error>(())
                })
                .expect("partial settlement");
            let interrupted = fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task");
            assert_eq!(interrupted.status, TaskStatus::Checked);
            assert!(interrupted.delivery_pending);

            fixture
                .runtime
                .recover_interrupted_jobs(true)
                .await
                .expect("recover known rejection");
            let settled = fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task");
            assert_eq!(settled.status, TaskStatus::Failed);
            assert!(!settled.delivery_pending);
            assert_eq!(settled.failure.as_deref(), Some("merge rejected"));
            assert!(
                !fixture
                    .runtime
                    .engine
                    .with(|connection| {
                        store::delivery_merge_dispatched(connection, fixture.task_id)
                    })
                    .expect("dispatch"),
                "recovery clears the settled dispatch"
            );
        }
    }

    #[tokio::test]
    async fn ambiguous_merge_response_records_a_verified_merge() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        fixture
            .merge_5xx_after_success
            .store(true, Ordering::SeqCst);
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("verified merge");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn cancel_before_dispatch_prevents_merge() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        let cancelled = fixture
            .runtime
            .engine
            .with(|connection| store::cancel_task(connection, fixture.task_id))
            .expect("cancel");
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        let error = fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect_err("cancelled task must not dispatch");
        assert!(matches!(error, crate::error::Error::Conflict(_)));
    }

    #[tokio::test]
    async fn cancel_after_dispatch_records_the_merge_outcome() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        let error = fixture
            .runtime
            .engine
            .with(|connection| store::cancel_task(connection, fixture.task_id))
            .expect_err("dispatched merge cannot be cancelled");
        assert!(matches!(error, crate::error::Error::Conflict(_)));
        let merged = fixture
            .runtime
            .engine
            .with(|connection| store::mark_task_merged(connection, fixture.task_id, None))
            .expect("actual merge outcome");
        assert_eq!(merged.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn a_successful_merge_response_left_before_task_settlement_recovers_without_another_merge()
     {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
            })
            .expect("successful response");
        let integrated = "e".repeat(40);
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(integrated);
        }
        assert!(
            fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch"),
            "a successful response stays dispatched until its Task settles"
        );

        fixture
            .runtime
            .recover_interrupted_jobs(true)
            .await
            .expect("recover successful merge");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        let merge_commit_sha = fixture
            .runtime
            .engine
            .with(|connection| {
                Ok(connection.query_row(
                    "SELECT merge_commit_sha FROM pull_requests WHERE task_id = ?1",
                    [fixture.task_id],
                    |row| row.get::<_, Option<String>>(0),
                )?)
            })
            .expect("merged pull request fact");
        assert_eq!(merge_commit_sha.as_deref(), Some(integrated.as_str()));
        assert!(
            !fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch")
        );
        assert!(
            fixture.merges.lock().expect("merges").is_empty(),
            "recovering a successful response must not issue another merge"
        );
    }

    #[tokio::test]
    async fn a_definitive_closure_still_settles_a_successful_merge_response() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
            })
            .expect("successful response");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(false);
        }

        fixture
            .runtime
            .recover_interrupted_jobs(true)
            .await
            .expect("recover closure");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(!task.delivery_pending);
        assert!(
            !fixture
                .runtime
                .engine
                .with(|connection| {
                    store::delivery_merge_dispatched(connection, fixture.task_id)
                })
                .expect("dispatch")
        );
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn ordinary_observation_settles_a_successful_merge_without_a_second_merge() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.approve();
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::finish_delivery_job(connection, job.id, CodeJobStatus::Succeeded, None)
            })
            .expect("successful response");
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("a pending successful merge cannot dispatch another merge");
        assert!(
            matches!(error, crate::error::Error::Busy(_)),
            "unexpected error: {error}"
        );
        assert!(
            fixture.merges.lock().expect("merges").is_empty(),
            "the durable successful response blocks a second merge"
        );

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe successful merge");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::ConfirmMerged {
                task_id: fixture.task_id
            }
        );
        fixture
            .runtime
            .confirm_merged(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("confirm successful merge");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn interrupted_dispatched_merge_resolves_after_restart() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["state"] = json!("closed");
            pulls[0]["merged"] = json!(true);
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
        }
        fixture
            .runtime
            .recover_interrupted_jobs(true)
            .await
            .expect("recover merge");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn cancel_dispatched_open_merge_returns_conflict() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        let coordinator = crate::coordinator::Coordinator::new(Arc::clone(&fixture.runtime.engine));
        let error = coordinator
            .cancel_task(fixture.task_id)
            .await
            .expect_err("unobserved dispatched merge cannot be cancelled");
        assert!(matches!(error, crate::error::Error::Conflict(_)));
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
    }

    #[tokio::test]
    async fn cancel_after_observed_merge_returns_the_terminal_result() {
        let fixture = Fixture::new(true).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let job = fixture
            .runtime
            .engine
            .with(|connection| {
                store::start_delivery_job(
                    connection,
                    task.repository_id,
                    task.id,
                    crate::store::DeliveryJobKind::Merge,
                    &fixture.candidate,
                    Some(1),
                )
            })
            .expect("merge job");
        fixture
            .runtime
            .engine
            .with(|connection| store::dispatch_delivery_job(connection, job.id))
            .expect("dispatch");
        fixture
            .runtime
            .engine
            .with(|connection| store::mark_task_merged(connection, fixture.task_id, None))
            .expect("merged");
        let coordinator = crate::coordinator::Coordinator::new(Arc::clone(&fixture.runtime.engine));
        let observed = coordinator
            .cancel_task(fixture.task_id)
            .await
            .expect("observed terminal result");
        assert_eq!(observed.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn cancel_terminates_pending_delivery() {
        let fixture = Fixture::new(false).await;
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert!(task.delivery_pending);

        let coordinator = crate::coordinator::Coordinator::new(Arc::clone(&fixture.runtime.engine));
        let cancelled = coordinator.cancel_task(task.id).await.expect("cancel");
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
    }

    #[tokio::test]
    async fn publish_requires_the_authenticated_client_before_push() {
        let fixture = Fixture::new(false).await;
        let disabled = DeliveryRuntime::with_disabled(Arc::clone(&fixture.runtime.engine));
        let control = RunControl::detached();
        let error = disabled
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect_err("delivery token is required");
        assert!(matches!(error, crate::error::Error::Unavailable(_)));
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert!(task.published_sha.is_none());
        let branch = task.branch.expect("branch");
        let output = Command::new("git")
            .arg("-C")
            .arg(&fixture.remote_path)
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .output()
            .expect("git");
        assert!(
            !output.status.success(),
            "push must not run without a client"
        );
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

        *fixture.reviews.lock().expect("reviews") = vec![json!({
            "id": 1,
            "commit_id": fixture.candidate,
            "state": "DISMISSED",
            "body": "dismissed",
            "user": { "login": "compte-rendu" },
        })];
        *fixture.checks.lock().expect("checks") = vec![json!({
            "id": 10,
            "name": "compte-rendu",
            "status": "completed",
            "conclusion": "success",
        })];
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
    async fn manual_delivery_observes_the_latest_selected_check_from_each_source() {
        let fixture = Fixture::new(true).await;
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &RunControl::detached())
            .await
            .expect("publish");
        fixture.approve();
        let address = fixture.serve_manual_daemon().await;
        let client = reqwest::Client::new();
        let observe = async || {
            let response = client
                .post(format!(
                    "http://{address}/tasks/{}/observe",
                    fixture.task_id
                ))
                .send()
                .await
                .expect("observe");
            assert_eq!(response.status(), StatusCode::OK);
            response.json::<Value>().await.expect("observation")
        };
        let check = |run_id, suite_id, name, conclusion| {
            json!({
                "id": run_id,
                "check_suite": { "id": suite_id },
                "name": name,
                "status": "completed",
                "conclusion": conclusion,
            })
        };
        let fact = |run_id, suite_id, conclusion| {
            json!({
                "sha": fixture.candidate,
                "name": "compte-rendu",
                "run_id": run_id,
                "check_suite_id": suite_id,
                "status": "completed",
                "conclusion": conclusion,
            })
        };
        *fixture.checks.lock().unwrap() = vec![
            check(10, 100, "compte-rendu", "failure"),
            check(12, 100, "compte-rendu", "success"),
            check(30, 100, "unselected", "failure"),
        ];
        let observed = observe().await;
        assert_eq!(observed["checks"], json!([fact(12, 100, "success")]));
        assert_eq!(observed["check_outcome"]["status"], "passed");
        assert_eq!(observed["verdict"]["kind"], "start_merge_job");

        fixture
            .checks
            .lock()
            .unwrap()
            .push(check(11, 200, "compte-rendu", "failure"));
        let observed = observe().await;
        assert_eq!(
            observed["checks"],
            json!([fact(11, 200, "failure"), fact(12, 100, "success")])
        );
        assert_eq!(
            observed["check_outcome"],
            json!({
                "status": "failed",
                "failures": [{
                    "name": "compte-rendu",
                    "run_id": 11,
                    "check_suite_id": 200,
                    "conclusion": "failure",
                }],
            })
        );
        assert_eq!(
            observed["verdict"]["kind"],
            "start_check_failure_notify_job"
        );
        assert_eq!(observed["verdict"]["failed_run_ids"], json!([11]));

        let refused = client
            .post(format!("http://{address}/tasks/{}/merge", fixture.task_id))
            .send()
            .await
            .expect("merge response");
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let refused = refused.json::<Value>().await.expect("merge refusal");
        assert_eq!(refused["error"]["code"], "conflict");
        assert_eq!(
            refused["error"]["message"],
            "selected check compte-rendu (run #11) completed with failure"
        );
        assert!(fixture.merges.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rerun_success_unblocks_merge_after_an_earlier_failure() {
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
        *fixture.checks.lock().expect("checks") = vec![
            json!({
                "id": 10,
                "check_suite": { "id": 100 },
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "failure",
            }),
            json!({
                "id": 11,
                "check_suite": { "id": 100 },
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success",
            }),
        ];
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("the latest passing rerun releases the merge");
        assert_eq!(fixture.merges.lock().expect("merges").len(), 1);
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
    }

    #[tokio::test]
    async fn latest_failed_rerun_still_blocks_merge() {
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
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("the latest failing run must block merge");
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
    async fn same_named_check_in_another_workflow_still_blocks_merge() {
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
        *fixture.checks.lock().expect("checks") = vec![
            json!({
                "id": 10,
                "check_suite": { "id": 100 },
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "failure",
            }),
            json!({
                "id": 11,
                "check_suite": { "id": 200 },
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success",
            }),
        ];
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("an independent workflow keeps its own failed outcome");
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
    async fn same_named_checks_without_suite_identity_cannot_supersede_each_other() {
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
        *fixture.checks.lock().expect("checks") = vec![
            json!({
                "id": 10,
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "failure",
            }),
            json!({
                "id": 11,
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success",
            }),
        ];
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("unrelated check IDs cannot supersede each other by name");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        assert!(fixture.merges.lock().expect("merges").is_empty());
    }

    #[tokio::test]
    async fn refreshing_the_same_check_id_replaces_its_legacy_outcome() {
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
            "id": 10,
            "name": "compte-rendu",
            "status": "completed",
            "conclusion": "failure",
        })];
        let error = fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("the legacy failure still blocks");
        assert!(matches!(error, crate::error::Error::Busy(_)));
        *fixture.checks.lock().expect("checks") = vec![json!({
            "id": 10,
            "name": "compte-rendu",
            "status": "completed",
            "conclusion": "success",
        })];
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("refreshing the same check ID replaces its outcome");
        assert_eq!(fixture.merges.lock().expect("merges").len(), 1);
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
        for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::FORBIDDEN] {
            *fixture.review_error.lock().unwrap() = Some(status);
            let error = fixture
                .runtime
                .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
                .await
                .expect_err("incomplete refresh must fail closed");
            assert!(matches!(error, crate::error::Error::Busy(_)));
        }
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
                        wake_command: None,
                        merge_method: Default::default(),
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
            pulls[0]["merge_commit_sha"] = json!(fixture.candidate);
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
    async fn live_head_divergence_is_not_merged_and_requests_adoption() {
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
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "an unverified external head must not fail or merge the Task"
        );
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartAdoptNotifyJob {
                task_id: fixture.task_id,
                sha: "3333333333333333333333333333333333333333".to_owned(),
            }
        );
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

    #[tokio::test]
    async fn publication_reentry_records_the_pushed_sha_and_pr_facts_together() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("initial publish");
        let branch = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task")
            .branch
            .expect("branch");

        std::fs::write(fixture.repository_path.join("README.md"), "reentered\n")
            .expect("reentered file");
        git(&fixture.repository_path, &["add", "."]);
        git(
            &fixture.repository_path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "reentered repair",
            ],
        );
        let published = git(&fixture.repository_path, &["rev-parse", "HEAD"]);
        fixture.record_verified_follow_up(&published);
        // The push completed before the daemon crashed, so only the remote
        // branch moved; the durable publication still describes the old head.
        git(
            &fixture.repository_path,
            &[
                "push",
                fixture.remote_path.to_str().expect("remote path"),
                &format!("{published}:refs/heads/{branch}"),
            ],
        );
        let before = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(
            before.published_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );

        fixture
            .runtime
            .publish(fixture.task_id, &published, &control)
            .await
            .expect("publication re-entry");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.published_sha.as_deref(), Some(published.as_str()));
        let snapshot = fixture
            .runtime
            .engine
            .with(|connection| store::reconciliation_snapshots(connection))
            .expect("snapshots")
            .into_iter()
            .find(|snapshot| snapshot.repository_id == 1)
            .expect("repository snapshot");
        let delivery = snapshot
            .delivery_tasks
            .into_iter()
            .next()
            .expect("delivery task");
        assert_eq!(
            delivery.pr.expect("pull request").head_sha.as_str(),
            published.as_str(),
            "published SHA and PR head must be recorded together"
        );
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.remote.lock().expect("pulls").len(), 1);
    }

    #[tokio::test]
    async fn a_stale_poll_cannot_overwrite_a_newer_publication() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("initial publish");
        let stale_observation = fixture
            .runtime
            .engine
            .with(|connection| store::delivery_observations(connection))
            .expect("observations")
            .into_iter()
            .find(|observation| observation.task_id == fixture.task_id)
            .expect("task observation");
        assert_eq!(
            stale_observation.published_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );

        std::fs::write(
            fixture.repository_path.join("README.md"),
            "published repair\n",
        )
        .expect("repair file");
        git(&fixture.repository_path, &["add", "."]);
        git(
            &fixture.repository_path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "published repair",
            ],
        );
        let published = git(&fixture.repository_path, &["rev-parse", "HEAD"]);
        fixture.record_verified_follow_up(&published);
        fixture
            .runtime
            .publish(fixture.task_id, &published, &control)
            .await
            .expect("publish repair");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.published_sha.as_deref(), Some(published.as_str()));

        let client = fixture.runtime.client.as_ref().expect("client");
        fixture
            .runtime
            .observe(client, &stale_observation)
            .await
            .expect("stale poll is discarded");
        let snapshot = fixture
            .runtime
            .engine
            .with(|connection| store::reconciliation_snapshots(connection))
            .expect("snapshots")
            .into_iter()
            .find(|snapshot| snapshot.repository_id == 1)
            .expect("repository snapshot");
        let delivery = snapshot.delivery_task().expect("delivery task");
        assert_eq!(
            delivery
                .pr
                .as_ref()
                .expect("pull request")
                .head_sha
                .as_str(),
            published.as_str(),
            "the stale poll must not restore the old PR head"
        );
        assert_eq!(
            crate::reconcile::decide(&snapshot),
            crate::reconcile::Decision::Idle,
            "a discarded stale poll must not fail the repaired task"
        );

        {
            let mut pulls = fixture.remote.lock().expect("pulls");
            pulls[0]["head"]["sha"] = json!("3333333333333333333333333333333333333333");
        }
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe genuine divergence");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartAdoptNotifyJob {
                task_id: fixture.task_id,
                sha: "3333333333333333333333333333333333333333".to_owned(),
            },
            "an external head pauses delivery for an adoption decision"
        );
    }

    #[tokio::test]
    async fn auto_delivery_posts_verified_repair_evidence_on_the_same_pull_request() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("initial publish");
        assert_eq!(fixture.creates.load(Ordering::SeqCst), 1);

        *fixture.reviews.lock().expect("reviews") = vec![json!({
            "id": 5,
            "commit_id": fixture.candidate,
            "state": "CHANGES_REQUESTED",
            "body": "Please repair this branch.",
            "submitted_at": "2026-01-01T00:00:05Z",
            "user": { "login": "compte-rendu" },
        })];
        *fixture.comments.lock().expect("comments") = vec![
            json!({
                "id": 100,
                "pull_request_review_id": 5,
                "commit_id": fixture.candidate,
                "path": "README.md",
                "line": 1,
                "body": "covered by the triggering review",
                "user": { "login": "compte-rendu" },
            }),
            json!({
                "id": 101,
                "pull_request_review_id": 6,
                "commit_id": fixture.candidate,
                "path": "README.md",
                "line": 1,
                "body": "bystander comment",
                "user": { "login": "bystander" },
            }),
            json!({
                "id": 102,
                "pull_request_review_id": 5,
                "commit_id": "3333333333333333333333333333333333333333",
                "path": "README.md",
                "line": 1,
                "body": "stale comment",
                "user": { "login": "compte-rendu" },
            }),
        ];
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe changes requested");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartRepairCodeJob {
                task_id: fixture.task_id,
                reviewed_sha: fixture.candidate.clone(),
                review_id: 5,
            }
        );

        std::fs::write(fixture.repository_path.join("README.md"), "repaired\n")
            .expect("repair file");
        git(&fixture.repository_path, &["add", "."]);
        git(
            &fixture.repository_path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "repaired",
            ],
        );
        let repaired = git(&fixture.repository_path, &["rev-parse", "HEAD"]);

        let (task, feedback, job) = fixture
            .runtime
            .engine
            .with(|connection| {
                let task = store::get_task(connection, fixture.task_id)?;
                let settings = task.delivery.clone().expect("delivery settings");
                let feedback = store::repair_feedback(
                    connection,
                    task.id,
                    &fixture.candidate,
                    5,
                    &settings.trusted_reviewers,
                    false,
                )?
                .expect("repair feedback");
                let job = store::start_repair_code_job(
                    connection,
                    task.repository_id,
                    task.id,
                    &feedback,
                    "test-namespace",
                )?
                .ok_or_else(|| crate::error::Error::busy("repair request is stale"))?;
                Ok((task, feedback, job))
            })
            .expect("repair job");
        assert_eq!(
            feedback.comments.len(),
            1,
            "bystander and stale comments must be excluded"
        );
        assert_eq!(job.source_sha, fixture.candidate);
        fixture
            .runtime
            .engine
            .with(|connection| store::record_code_job_candidate(connection, job.id, &repaired))
            .expect("record repaired candidate");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::finish_code_job(
                    connection,
                    job.id,
                    CodeJobStatus::Succeeded,
                    Some(&repaired),
                    &[store::CheckEvidence {
                        id: "repair-check".to_owned(),
                        kind: store::CheckKind::Acceptance,
                        command: "true".to_owned(),
                        status: store::CheckStatus::Passed,
                        exit_code: Some(0),
                        output: "repaired".to_owned(),
                    }],
                    None,
                    false,
                )
            })
            .expect("finish repair");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartPublishJob {
                task_id: task.id,
                expected_sha: repaired.clone(),
            }
        );

        fixture.edit_pull_metadata();
        let coordinator = Arc::new(crate::coordinator::Coordinator::with_delivery(
            Arc::clone(&fixture.runtime.engine),
            2,
            Arc::clone(&fixture.runtime),
        ));
        coordinator.start();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let task = fixture
                    .runtime
                    .engine
                    .with(|connection| store::get_task(connection, fixture.task_id))
                    .expect("task");
                if task.published_sha.as_deref() == Some(repaired.as_str()) {
                    break;
                }
                assert_eq!(task.status, TaskStatus::Checked, "{:?}", task.failure);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the auto coordinator published the repair");
        coordinator.shutdown().await;
        assert_eq!(
            fixture.creates.load(Ordering::SeqCst),
            1,
            "repair must reuse the existing pull request"
        );
        assert_eq!(fixture.remote.lock().expect("pulls").len(), 1);
        fixture.assert_pull_metadata_preserved();
        fixture
            .assert_republish_comment(&repaired, "passed acceptance check `repair-check`: `true`");
        let branch = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task")
            .branch
            .expect("branch");
        assert_eq!(
            git(
                &fixture.remote_path,
                &["rev-parse", &format!("refs/heads/{branch}")]
            ),
            repaired,
            "the repaired commit must fast-forward the same branch"
        );
        let current = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(current.status, TaskStatus::Checked);
        assert_eq!(current.candidate_sha.as_deref(), Some(repaired.as_str()));
        assert_eq!(current.published_sha.as_deref(), Some(repaired.as_str()));
        assert_eq!(current.pr_number, Some(1));
    }

    async fn commented_delivery(merge: bool) -> Fixture {
        let fixture = Fixture::new(merge).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        fixture.comment(1, "COMMENTED", "please review this boundary");
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe commented");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartNotifyJob {
                task_id: fixture.task_id,
                sha: fixture.candidate.clone(),
                review_id: 1,
            }
        );
        fixture
    }

    #[tokio::test]
    async fn commented_wakeup_runs_the_current_configured_command_with_bounded_facts() {
        let fixture = commented_delivery(false).await;
        let payload_path = fixture
            .repository_path
            .with_file_name("orchestrator-payload.json");
        fixture.configure_wake(Some(format!(
            "cat > {}",
            payload_path.to_str().expect("utf8")
        )));
        let control = RunControl::detached();
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("notify");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert!(task.delivery_pending);
        let payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&payload_path).expect("wakeup payload"))
                .expect("payload json");
        assert_eq!(payload["task_id"], fixture.task_id);
        assert_eq!(payload["sha"], fixture.candidate);
        assert_eq!(payload["review"]["review_id"], 1);
        assert_eq!(payload["review_state"], "COMMENTED");
        assert_eq!(payload["head_sha"], fixture.candidate);
        assert_eq!(payload["head_checks"][0]["name"], "compte-rendu");

        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("deduplicated notify");
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
            .expect("notify jobs");
        assert_eq!(jobs.len(), 1, "one wakeup per (sha, review_id)");
        assert_eq!(jobs[0].status, CodeJobStatus::Succeeded);
        let snapshot = fixture
            .runtime
            .engine
            .with(|connection| {
                store::load_delivery_task(connection, store::get_task(connection, fixture.task_id)?)
            })
            .expect("snapshot");
        assert_eq!(snapshot.reviews[0].state, "COMMENTED");
        assert_eq!(fixture.decision(), crate::reconcile::Decision::Idle);
    }

    #[tokio::test]
    async fn external_head_wakeup_declares_adoption_and_stays_pending() {
        let fixture = Fixture::new(false).await;
        let control = RunControl::detached();
        fixture
            .runtime
            .publish(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("publish");
        let external = "3333333333333333333333333333333333333333";
        fixture.remote.lock().expect("pulls")[0]["head"]["sha"] = json!(external);
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe external head");

        let payload_path = fixture
            .repository_path
            .with_file_name("adoption-payload.json");
        let environment_path = fixture
            .repository_path
            .with_file_name("adoption-environment.txt");
        fixture.configure_wake(Some(format!(
            "cat > {} && env > {}",
            payload_path.to_str().expect("utf8"),
            environment_path.to_str().expect("utf8")
        )));
        fixture
            .runtime
            .notify_adoption_with_outcome(fixture.task_id, external, &control)
            .await
            .expect("adoption wakeup");

        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert_eq!(
            task.candidate_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );
        assert_eq!(
            task.published_sha.as_deref(),
            Some(fixture.candidate.as_str())
        );
        let payload: Value = serde_json::from_str(
            &std::fs::read_to_string(&payload_path).expect("adoption payload"),
        )
        .expect("payload json");
        assert_eq!(payload["sha"], external);
        assert_eq!(payload["action"], "adopt");
        assert_eq!(payload["review_state"], "HEAD_CHANGED");
        assert_eq!(payload["published_sha"], fixture.candidate);
        assert_eq!(payload["head_sha"], external);
        let environment = std::fs::read_to_string(&environment_path).expect("adoption environment");
        assert!(
            environment.contains("USINE_NOTIFY_ACTION=adopt"),
            "{environment}"
        );
        assert!(
            environment.contains(&format!("USINE_NOTIFY_SHA={external}")),
            "{environment}"
        );
        assert!(
            environment.contains(&format!("USINE_NOTIFY_PUBLISHED_SHA={}", fixture.candidate)),
            "{environment}"
        );

        assert_eq!(
            fixture
                .runtime
                .notify_adoption_with_outcome(fixture.task_id, external, &control)
                .await
                .expect("deduplicated adoption wakeup"),
            NotifyOutcome::Skipped
        );
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
            .expect("notify jobs");
        assert_eq!(jobs.len(), 1, "one wakeup per external head");
        assert_eq!(fixture.decision(), crate::reconcile::Decision::Idle);
    }

    #[tokio::test]
    async fn unconfigured_or_failing_wakeup_preserves_the_task_and_retries() {
        for command in [None, Some("exit 9".to_owned())] {
            let fixture = commented_delivery(false).await;
            fixture.configure_wake(command);
            let control = RunControl::detached();
            let error = fixture
                .runtime
                .notify(fixture.task_id, &fixture.candidate, 1, &control)
                .await
                .expect_err("wakeup must report the failed attempt");
            assert!(
                error.to_string().contains("wakeup"),
                "unexpected wakeup error: {error}"
            );
            let task = fixture
                .runtime
                .engine
                .with(|connection| store::get_task(connection, fixture.task_id))
                .expect("task");
            assert_eq!(task.status, TaskStatus::AwaitingDecision);
            assert!(task.delivery_pending);
            assert!(
                task.failure.is_none(),
                "wake diagnostics stay on the notification attempts"
            );
            let jobs = fixture
                .runtime
                .engine
                .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
                .expect("notify jobs");
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].status, CodeJobStatus::Failed);
            assert!(
                jobs[0]
                    .failure
                    .as_deref()
                    .is_some_and(|failure| failure.contains("wakeup")),
                "the attempt keeps its wake diagnostic"
            );
            assert!(
                fixture
                    .runtime
                    .notify_with_outcome(fixture.task_id, &fixture.candidate, 1, &control)
                    .await
                    .expect("backoff is not an error")
                    == NotifyOutcome::Skipped,
                "a failed wakeup waits for its bounded backoff"
            );
            assert_eq!(
                fixture
                    .runtime
                    .engine
                    .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
                    .expect("notify jobs")
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn a_retry_uses_the_current_repository_wake_command_and_keeps_bound_review_facts() {
        let fixture = commented_delivery(false).await;
        let control = RunControl::detached();
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let bound = task.delivery.clone().expect("bound delivery");
        assert!(bound.wake_command.is_none());
        assert_eq!(bound.trusted_reviewers, vec!["compte-rendu".to_owned()]);
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("the task has no wake command yet");

        let payload_path = fixture
            .repository_path
            .with_file_name("retry-orchestrator-payload.json");
        let command = format!("cat > {}", payload_path.to_str().expect("utf8"));
        fixture
            .runtime
            .engine
            .with(|connection| {
                let task = store::get_task(connection, fixture.task_id)?;
                store::update_repository(
                    connection,
                    task.repository_id,
                    &store::RepositoryUpdate {
                        trusted_reviewers: Some(Some(vec!["different-reviewer".to_owned()])),
                        wake_command: Some(Some(command)),
                        ..store::RepositoryUpdate::default()
                    },
                )?;
                connection.execute(
                    "UPDATE notify_jobs SET finished_at_ms = finished_at_ms - 60000 \
                     WHERE task_id = ?1",
                    [fixture.task_id],
                )?;
                Ok::<(), crate::error::Error>(())
            })
            .expect("current repository settings");
        let retried = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        let bound_after = retried.delivery.clone().expect("bound delivery");
        assert!(bound_after.wake_command.is_none());
        assert_eq!(
            bound_after.trusted_reviewers,
            vec!["compte-rendu".to_owned()],
            "current repository trust changes do not rewrite the Task's bound review trust"
        );

        assert_eq!(
            fixture
                .runtime
                .notify_with_outcome(fixture.task_id, &fixture.candidate, 1, &control)
                .await
                .expect("the newly configured command runs the retry"),
            NotifyOutcome::Delivered
        );
        let payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&payload_path).expect("retry payload"))
                .expect("payload json");
        assert_eq!(payload["task_id"], fixture.task_id);
        assert_eq!(payload["sha"], fixture.candidate);
        assert_eq!(payload["head_sha"], fixture.candidate);
        assert_eq!(payload["review"]["review_id"], 1);
        assert_eq!(payload["review"]["author"], "compte-rendu");
        assert_eq!(payload["review_state"], "COMMENTED");
    }

    #[tokio::test]
    async fn failed_wakeups_retry_with_backoff_and_success_is_deduplicated() {
        let fixture = commented_delivery(false).await;
        fixture.configure_wake(Some("exit 9".to_owned()));
        let control = RunControl::detached();
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("first wakeup fails");
        assert_eq!(
            fixture
                .runtime
                .notify_with_outcome(fixture.task_id, &fixture.candidate, 1, &control)
                .await
                .expect("immediate retry is deferred"),
            NotifyOutcome::Skipped
        );
        assert_eq!(
            fixture
                .runtime
                .engine
                .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
                .expect("notify jobs")
                .len(),
            1
        );

        fixture
            .runtime
            .engine
            .with(|connection| {
                connection.execute(
                    "UPDATE notify_jobs SET finished_at_ms = finished_at_ms - 60000 \
                     WHERE task_id = ?1",
                    [fixture.task_id],
                )?;
                Ok::<_, crate::error::Error>(())
            })
            .expect("expire backoff");
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("second wakeup fails");
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
            .expect("notify jobs");
        assert_eq!(
            jobs.len(),
            2,
            "the failed attempt keeps its own diagnostics"
        );
        assert!(jobs.iter().all(|job| job.status == CodeJobStatus::Failed));

        fixture.configure_wake(Some("cat >/dev/null".to_owned()));
        fixture
            .runtime
            .engine
            .with(|connection| {
                connection.execute(
                    "UPDATE notify_jobs SET finished_at_ms = finished_at_ms - 60000 \
                     WHERE task_id = ?1",
                    [fixture.task_id],
                )?;
                Ok::<_, crate::error::Error>(())
            })
            .expect("expire backoff");
        assert_eq!(
            fixture
                .runtime
                .notify_with_outcome(fixture.task_id, &fixture.candidate, 1, &control)
                .await
                .expect("retry succeeds"),
            NotifyOutcome::Delivered
        );
        assert_eq!(
            fixture
                .runtime
                .notify_with_outcome(fixture.task_id, &fixture.candidate, 1, &control)
                .await
                .expect("successful wakeup is terminal"),
            NotifyOutcome::Skipped
        );
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
            .expect("notify jobs");
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[2].status, CodeJobStatus::Succeeded);
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert!(task.delivery_pending);
        assert!(task.failure.is_none());
    }

    #[test]
    fn wake_command_removes_the_delivery_token_from_its_environment() {
        let temporary = TempDir::new().expect("temp");
        let output = temporary.path().join("wake-environment");
        let status = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--ignored",
                "--exact",
                "delivery::tests::wake_command_child_with_dummy_token",
            ])
            .env("USINE_GITHUB_TOKEN", "usine-test-dummy-token")
            .env("USINE_TEST_WAKE_OUTPUT", &output)
            .status()
            .expect("child test process");
        assert!(status.success(), "the helper test process must pass");
        assert_eq!(
            std::fs::read_to_string(&output).expect("wake environment marker"),
            "unset",
            "the wake command must not inherit the host delivery token"
        );
    }

    #[tokio::test]
    #[ignore = "child test process run with a dummy delivery token"]
    async fn wake_command_child_with_dummy_token() {
        let command = concat!(
            "cat >/dev/null; ",
            "if [ -n \"${USINE_GITHUB_TOKEN+x}\" ]; then ",
            "printf '%s' \"$USINE_GITHUB_TOKEN\"; else printf unset; fi ",
            "> \"$USINE_TEST_WAKE_OUTPUT\""
        );
        let run = run_wake_command(
            command,
            "{}",
            7,
            "2222222222222222222222222222222222222222",
            9,
            &RunControl::detached(),
        )
        .await;
        assert!(
            matches!(run, WakeRun::Succeeded),
            "the wake command must run without the host delivery token: {run:?}"
        );
    }

    #[tokio::test]
    async fn a_wakeup_that_closes_stdin_before_the_payload_is_written_fails_closed() {
        let fixture = commented_delivery(false).await;
        let checks = (0..50)
            .map(|index| store::CheckEvidence {
                id: format!("check-{index}"),
                kind: store::CheckKind::Acceptance,
                command: "true".to_owned(),
                status: store::CheckStatus::Passed,
                exit_code: Some(0),
                output: "x".repeat(4096),
            })
            .collect::<Vec<_>>();
        let checks = serde_json::to_string(&checks).expect("checks json");
        fixture
            .runtime
            .engine
            .with(|connection| {
                connection.execute(
                    "UPDATE code_jobs SET checks = ?1 WHERE task_id = ?2",
                    rusqlite::params![checks, fixture.task_id],
                )?;
                Ok::<(), crate::error::Error>(())
            })
            .expect("large local checks");
        fixture.configure_wake(Some("exec 0<&-; sleep 1; exit 0".to_owned()));
        let control = RunControl::detached();
        let error = fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect_err("a lost payload must fail the wakeup");
        assert!(
            error.to_string().contains("stdin") || error.to_string().contains("payload"),
            "unexpected wakeup error: {error}"
        );
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert!(task.delivery_pending);
        let jobs = fixture
            .runtime
            .engine
            .with(|connection| store::list_notify_jobs(connection, fixture.task_id))
            .expect("notify jobs");
        assert_eq!(jobs[0].status, CodeJobStatus::Failed);
    }

    #[tokio::test]
    async fn a_merge_decision_merges_the_expected_head_without_an_approved_review() {
        let fixture = commented_delivery(true).await;
        fixture.configure_wake(Some("cat >/dev/null".to_owned()));
        let control = RunControl::detached();
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("notify");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::record_decision(
                    connection,
                    fixture.task_id,
                    &fixture.candidate,
                    1,
                    store::TaskDecision::Merge,
                )
            })
            .expect("merge decision");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartMergeJob {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
                pr_number: 1,
            }
        );
        fixture
            .runtime
            .merge(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("decision merge");
        assert_eq!(fixture.merges.lock().expect("merges").len(), 1);
        assert_eq!(
            fixture.merges.lock().expect("merges")[0]["sha"],
            fixture.candidate
        );
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::Merged);
        let snapshot = fixture
            .runtime
            .engine
            .with(|connection| {
                store::load_delivery_task(connection, store::get_task(connection, fixture.task_id)?)
            })
            .expect("snapshot");
        assert_eq!(snapshot.reviews[0].state, "COMMENTED");
    }

    #[tokio::test]
    async fn a_merge_decision_without_authority_releases_reviewed_pr() {
        let fixture = commented_delivery(false).await;
        fixture.configure_wake(Some("cat >/dev/null".to_owned()));
        let control = RunControl::detached();
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("notify");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::record_decision(
                    connection,
                    fixture.task_id,
                    &fixture.candidate,
                    1,
                    store::TaskDecision::Merge,
                )
            })
            .expect("merge decision");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::FinishReviewedPr {
                task_id: fixture.task_id,
                expected_sha: fixture.candidate.clone(),
            }
        );
        fixture
            .runtime
            .finish_reviewed(fixture.task_id, &fixture.candidate, &control)
            .await
            .expect("reviewed decision");
        let task = fixture
            .runtime
            .engine
            .with(|connection| store::get_task(connection, fixture.task_id))
            .expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        assert_eq!(fixture.merges.lock().expect("merges").len(), 0);
    }

    #[tokio::test]
    async fn a_repair_decision_routes_to_a_commented_review_repair() {
        let fixture = commented_delivery(false).await;
        fixture.configure_wake(Some("cat >/dev/null".to_owned()));
        let control = RunControl::detached();
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("notify");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::record_decision(
                    connection,
                    fixture.task_id,
                    &fixture.candidate,
                    1,
                    store::TaskDecision::Repair,
                )
            })
            .expect("repair decision");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartRepairCodeJob {
                task_id: fixture.task_id,
                reviewed_sha: fixture.candidate.clone(),
                review_id: 1,
            }
        );
        let (task, feedback, job) = fixture
            .runtime
            .engine
            .with(|connection| {
                let task = store::get_task(connection, fixture.task_id)?;
                let settings = task.delivery.clone().expect("settings");
                let feedback = store::repair_feedback(
                    connection,
                    task.id,
                    &fixture.candidate,
                    1,
                    &settings.trusted_reviewers,
                    true,
                )?
                .expect("commented feedback");
                let job = store::start_repair_code_job(
                    connection,
                    task.repository_id,
                    task.id,
                    &feedback,
                    "test-namespace",
                )?
                .expect("repair job");
                Ok::<_, crate::error::Error>((task, feedback, job))
            })
            .expect("repair");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(feedback.body, "please review this boundary");
        assert_eq!(job.source_sha, fixture.candidate);
        assert_eq!(job.repair_review_id, Some(1));
        let snapshot = fixture
            .runtime
            .engine
            .with(|connection| {
                store::load_delivery_task(connection, store::get_task(connection, fixture.task_id)?)
            })
            .expect("snapshot");
        assert_eq!(
            snapshot.reviews[0].state, "COMMENTED",
            "the original review fact must survive the repair decision"
        );
    }

    #[tokio::test]
    async fn a_newer_changes_requested_overrides_a_recorded_merge_decision() {
        let fixture = commented_delivery(true).await;
        fixture.configure_wake(Some("cat >/dev/null".to_owned()));
        let control = RunControl::detached();
        fixture
            .runtime
            .notify(fixture.task_id, &fixture.candidate, 1, &control)
            .await
            .expect("notify");
        fixture
            .runtime
            .engine
            .with(|connection| {
                store::record_decision(
                    connection,
                    fixture.task_id,
                    &fixture.candidate,
                    1,
                    store::TaskDecision::Merge,
                )
            })
            .expect("merge decision");
        *fixture.reviews.lock().expect("reviews") = vec![
            json!({
                "id": 1,
                "commit_id": fixture.candidate,
                "state": "COMMENTED",
                "body": "noted",
                "submitted_at": "2026-01-02T03:04:05Z",
                "user": { "login": "compte-rendu" },
            }),
            json!({
                "id": 2,
                "commit_id": fixture.candidate,
                "state": "CHANGES_REQUESTED",
                "body": "blocking issue",
                "submitted_at": "2026-01-03T03:04:05Z",
                "user": { "login": "compte-rendu" },
            }),
        ];
        fixture
            .runtime
            .observe_all()
            .await
            .expect("observe newer changes requested");
        assert_eq!(
            fixture.decision(),
            crate::reconcile::Decision::StartRepairCodeJob {
                task_id: fixture.task_id,
                reviewed_sha: fixture.candidate.clone(),
                review_id: 2,
            }
        );
        assert_eq!(fixture.merges.lock().expect("merges").len(), 0);
    }
}
