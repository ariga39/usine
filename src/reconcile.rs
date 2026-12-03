use serde::Serialize;
use sha2::Digest;

use crate::store::{
    Campaign, CampaignStatus, CheckFact, CheckStatus, DeliverySettings, DeliveryTaskSnapshot,
    PullRequestFact, RepositorySnapshot, ReviewFact, TaskDecision, TaskStatus,
};

/// The single next action for one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decision {
    /// Nothing can start until a durable fact changes.
    Idle,
    /// Start one `CodeJob` for the oldest admitted Task.
    StartCodeJob { task_id: i64 },
    /// Start one repair `CodeJob` seeded at the reviewed commit.
    StartRepairCodeJob {
        task_id: i64,
        reviewed_sha: String,
        review_id: i64,
    },
    /// Synchronize one exact candidate with the observed base commit before
    /// the merge can proceed.
    StartSyncCodeJob {
        task_id: i64,
        expected_sha: String,
        base_sha: String,
    },
    /// Settle an incompatible automatic sync for an exact candidate and base.
    RefuseSyncCodeJob {
        task_id: i64,
        expected_sha: String,
        base_sha: String,
    },
    /// Wake the responsible orchestrator once for one `COMMENTED` review.
    StartNotifyJob {
        task_id: i64,
        sha: String,
        review_id: i64,
    },
    /// Wake the responsible orchestrator once for an external head change.
    StartAdoptNotifyJob { task_id: i64, sha: String },
    /// Fetch and verify one adopted external head before delivery resumes.
    StartAdoptCodeJob { task_id: i64, sha: String },
    /// Wake the responsible orchestrator once for terminal selected-check
    /// failures on the exact candidate.
    StartCheckFailureNotifyJob {
        task_id: i64,
        sha: String,
        failed_run_ids: Vec<i64>,
    },
    /// Start one repair `CodeJob` for the exact failed selected checks.
    StartCheckFailureRepairCodeJob {
        task_id: i64,
        reviewed_sha: String,
        failed_run_ids: Vec<i64>,
    },
    /// Push the verified candidate and create or reuse its pull request.
    StartPublishJob { task_id: i64, expected_sha: String },
    /// Finish without merging once the exact PR head is still cleared.
    FinishReviewedPr { task_id: i64, expected_sha: String },
    /// Confirm a pull request already merged by Usine's expected-SHA MergeJob.
    ConfirmMerged { task_id: i64 },
    /// Merge the exact checked head with the expected SHA.
    StartMergeJob {
        task_id: i64,
        expected_sha: String,
        pr_number: i64,
    },
    /// Stop the Task because delivery facts no longer match safely.
    FailTask { task_id: i64, failure: String },
}

/// The single next Campaign assessment action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CampaignDecision {
    /// Nothing can start until a durable fact changes.
    Idle,
    /// Wake the responsible orchestrator once for one exact evidence frontier.
    StartAssessment { campaign_id: i64, trigger: String },
}

/// One stable digest of every proposal's exact-SHA delivery and check evidence.
///
/// The digest deliberately excludes notification, checkpoint, and assessment
/// rows so repeated reconciliation over unchanged Task facts converges on the
/// same deduplication key.
pub fn campaign_evidence_hash(campaign: &Campaign) -> String {
    let mut evidence = Vec::with_capacity(campaign.proposals.len());
    for proposal in &campaign.proposals {
        let delivery = proposal.delivery.as_ref();
        let local_checks = proposal
            .checks
            .iter()
            .map(|check| (&check.id, check.kind, check.status, check.exit_code))
            .collect::<Vec<_>>();
        let head_checks = proposal
            .head_checks
            .iter()
            .map(|check| {
                (
                    &check.name,
                    check.run_id,
                    check.check_suite_id,
                    &check.status,
                    check.conclusion.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        evidence.push(format!(
            "id={};key={};repo={};base={};corrective={};resolves={};status={:?};\
             task={};candidate={};failure={};configured={};required={:?};\
             base_branch={:?};branch={:?};published={:?};pr_number={:?};pr_state={:?};\
             pr_head={:?};pr_head_ref={:?};pr_base={:?};pr_merged={};pr_url={:?};\
             local={local_checks:?};head={head_checks:?}",
            proposal.id,
            proposal.key,
            proposal.repository_id,
            proposal.base_sha,
            proposal.corrective,
            proposal.resolves.as_deref().unwrap_or("-"),
            proposal.task_status,
            proposal.task_id.unwrap_or_default(),
            proposal.task_candidate_sha.as_deref().unwrap_or("-"),
            proposal.task_failure.as_deref().unwrap_or("-"),
            proposal.delivery_configured,
            proposal.required_checks,
            proposal.delivery_base_branch,
            delivery.and_then(|delivery| delivery.branch.as_deref()),
            delivery.and_then(|delivery| delivery.published_sha.as_deref()),
            delivery.and_then(|delivery| delivery.pr_number),
            delivery.and_then(|delivery| delivery.pr_state.as_deref()),
            delivery.and_then(|delivery| delivery.pr_head_sha.as_deref()),
            delivery.and_then(|delivery| delivery.pr_head_ref.as_deref()),
            delivery.and_then(|delivery| delivery.pr_base_branch.as_deref()),
            delivery.is_some_and(|delivery| delivery.pr_merged),
            delivery.and_then(|delivery| delivery.pr_url.as_deref()),
        ));
    }
    let digest = sha2::Sha256::digest(evidence.join("\n").as_bytes());
    format!("{digest:x}")
}

/// Whether every released frontier Task has settled into a terminal state.
///
/// Proposals that have not been released yet are not on the current frontier,
/// so downstream work does not postpone the assessment wakeup for its
/// predecessors.
pub fn campaign_frontier_settled(campaign: &Campaign) -> bool {
    let mut released = 0usize;
    for proposal in &campaign.proposals {
        if proposal.task_id.is_none() {
            continue;
        }
        released += 1;
        if !proposal
            .task_status
            .is_some_and(|status| settlement_status(status, proposal.delivery_configured))
        {
            return false;
        }
    }
    released > 0
}

fn settlement_status(status: TaskStatus, delivery_configured: bool) -> bool {
    match status {
        TaskStatus::Checked => !delivery_configured,
        TaskStatus::Merged
        | TaskStatus::ReviewedPr
        | TaskStatus::Failed
        | TaskStatus::Cancelled => true,
        TaskStatus::Admitted | TaskStatus::AwaitingDecision => false,
    }
}

/// Deterministic acceptance over the exact evidence delivered to the orchestrator.
///
/// A Goal is only satisfied when every proposal has an exact candidate SHA and
/// a settled Task whose delivery and local check evidence agree. The
/// orchestrator's verdict cannot substitute for any of these facts.
pub fn campaign_evidence_satisfied(campaign: &Campaign) -> bool {
    if campaign.proposals.is_empty() {
        return false;
    }
    let required_satisfied = campaign
        .proposals
        .iter()
        .filter(|proposal| !proposal.corrective || proposal.resolves.is_none())
        .all(|proposal| {
            proposal_satisfied(proposal) || resolved_by_satisfied_corrective(campaign, proposal)
        });
    if !required_satisfied {
        return false;
    }
    campaign
        .proposals
        .iter()
        .filter(|proposal| proposal.corrective && proposal.resolves.is_some())
        .all(|attempt| proposal_satisfied(attempt) || campaign_proposal_settled(attempt))
}

/// Whether a Campaign proposal has finished executing for evidence purposes.
///
/// A delivery-configured `checked` Task still has publication or merge work to
/// do, so it is not settled. Admitted, unreleased, and awaiting-decision work
/// are likewise still active.
pub(crate) fn campaign_proposal_settled(proposal: &crate::store::CampaignTask) -> bool {
    match proposal.task_status {
        Some(
            TaskStatus::Merged
            | TaskStatus::ReviewedPr
            | TaskStatus::Failed
            | TaskStatus::Cancelled,
        ) => true,
        Some(TaskStatus::Checked) => !proposal.delivery_configured,
        Some(TaskStatus::Admitted | TaskStatus::AwaitingDecision) | None => false,
    }
}

/// Whether this settled required proposal's bound evidence can be replaced.
pub(crate) fn campaign_proposal_replaceable(proposal: &crate::store::CampaignTask) -> bool {
    campaign_proposal_settled(proposal) && !proposal_satisfied(proposal)
}

fn resolved_by_satisfied_corrective(
    campaign: &Campaign,
    proposal: &crate::store::CampaignTask,
) -> bool {
    campaign.proposals.iter().any(|candidate| {
        candidate.corrective
            && candidate.resolves.as_deref() == Some(proposal.key.as_str())
            && proposal_satisfied(candidate)
    })
}

fn proposal_satisfied(proposal: &crate::store::CampaignTask) -> bool {
    let Some(status) = proposal.task_status else {
        return false;
    };
    let Some(candidate) = proposal.task_candidate_sha.as_deref() else {
        return false;
    };
    if !is_exact_sha(candidate) || proposal.task_failure.is_some() {
        return false;
    }
    if proposal
        .checks
        .iter()
        .any(|check| check.status != CheckStatus::Passed)
    {
        return false;
    }
    if !proposal.delivery_configured {
        return status == TaskStatus::Checked;
    }
    if !matches!(status, TaskStatus::Merged | TaskStatus::ReviewedPr) {
        return false;
    }
    for name in &proposal.required_checks {
        let mut latest = latest_check_results(proposal.head_checks.iter().filter_map(|check| {
            (&check.name == name).then_some((check.check_suite_id, check.run_id, check))
        }));
        let passes = latest.len() > 0
            && latest.all(|check| check_passed_parts(&check.status, check.conclusion.as_deref()));
        if !passes {
            return false;
        }
    }
    let Some(delivery) = proposal.delivery.as_ref() else {
        return false;
    };
    if delivery.published_sha.as_deref() != Some(candidate) {
        return false;
    }
    if delivery.pr_number.is_none()
        || delivery.pr_head_sha.as_deref() != Some(candidate)
        || delivery.branch.as_deref() != delivery.pr_head_ref.as_deref()
        || proposal.delivery_base_branch.as_deref() != delivery.pr_base_branch.as_deref()
    {
        return false;
    }
    match status {
        TaskStatus::Merged => delivery.pr_merged && delivery.pr_state.as_deref() == Some("closed"),
        TaskStatus::ReviewedPr => {
            (!delivery.pr_merged && delivery.pr_state.as_deref() == Some("open"))
                || (delivery.pr_merged && delivery.pr_state.as_deref() == Some("closed"))
        }
        _ => false,
    }
}

fn is_exact_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Decide whether this Campaign needs one new orchestrator assessment wakeup.
pub fn decide_campaign(campaign: &Campaign) -> CampaignDecision {
    if campaign.status != CampaignStatus::Published {
        return CampaignDecision::Idle;
    }
    if campaign
        .notifications
        .iter()
        .any(|notification| notification.status == crate::store::CodeJobStatus::Running)
    {
        return CampaignDecision::Idle;
    }
    let evidence_hash = campaign_evidence_hash(campaign);
    for checkpoint in &campaign.checkpoints {
        let prefix = format!("checkpoint:{checkpoint}:");
        if !campaign
            .notifications
            .iter()
            .any(|notification| notification.trigger.starts_with(&prefix))
        {
            return CampaignDecision::StartAssessment {
                campaign_id: campaign.id,
                trigger: format!("{prefix}{evidence_hash}"),
            };
        }
    }
    if !campaign_frontier_settled(campaign) {
        return CampaignDecision::Idle;
    }
    if campaign
        .notifications
        .iter()
        .any(|notification| notification.evidence_hash == evidence_hash)
    {
        return CampaignDecision::Idle;
    }
    CampaignDecision::StartAssessment {
        campaign_id: campaign.id,
        trigger: format!("frontier:{evidence_hash}"),
    }
}

/// Decide the next action from the current durable snapshot.
///
/// The decision is pure and level-triggered: repeated calls over unchanged
/// facts return the same action, and every wait is resolved by a new fact
/// (admission, configuration, completion, cancellation, poll, or restart
/// recovery).
pub fn decide(snapshot: &RepositorySnapshot) -> Decision {
    decide_all(snapshot)
        .into_iter()
        .next()
        .unwrap_or(Decision::Idle)
}

/// Decide every action that may start for one repository in the current pass.
///
/// Delivery and review work is independent per Task. Local `CodeJob` work may
/// run concurrently for independent Tasks in the same repository; the daemon's
/// `max_concurrent_code_jobs` claim decides how many actually start. Merges stay
/// serialized across the repository even when several Tasks are review-ready.
pub fn decide_all(snapshot: &RepositorySnapshot) -> Vec<Decision> {
    if !snapshot.configured || snapshot.cleanup_pending {
        return Vec::new();
    }
    let mut decisions = Vec::new();
    let mut merge_busy = snapshot.merge_pending;
    for delivery in &snapshot.delivery_tasks {
        let task_id = delivery.task.id;
        let Some(settings) = delivery.task.delivery.as_ref() else {
            decisions.push(Decision::FailTask {
                task_id,
                failure: "delivery task has no bound GitHub delivery settings".to_owned(),
            });
            continue;
        };
        let decision = decide_delivery(settings, delivery);
        if let (
            Decision::StartSyncCodeJob {
                expected_sha,
                base_sha,
                ..
            },
            true,
        ) = (
            &decision,
            delivery.task.merge_commit_sync_conflict().is_some(),
        ) {
            decisions.push(Decision::RefuseSyncCodeJob {
                task_id,
                expected_sha: expected_sha.clone(),
                base_sha: base_sha.clone(),
            });
            continue;
        }
        let needs_author = matches!(
            decision,
            Decision::StartRepairCodeJob { .. }
                | Decision::StartSyncCodeJob { .. }
                | Decision::StartCheckFailureRepairCodeJob { .. }
        );
        if needs_author && !snapshot.author_configured {
            continue;
        }
        if matches!(decision, Decision::StartMergeJob { .. }) {
            if merge_busy {
                continue;
            }
            merge_busy = true;
        }
        if decision != Decision::Idle {
            decisions.push(decision);
        }
    }
    if snapshot.author_configured {
        decisions.extend(
            snapshot
                .queued
                .iter()
                .map(|task| Decision::StartCodeJob { task_id: task.id }),
        );
    }
    decisions
}

/// Select the first Task proposal whose dependencies have all been satisfied.
///
/// A same-repository predecessor must reach `merged`; a predecessor in another
/// repository releases downstream work at `reviewed_pr` or `merged`. Unreleased
/// proposals and every non-release terminal state keep the dependent waiting, so
/// the decision is level-triggered over durable Task status.
/// Whether this exact proposal is ready to release, independent of its rank.
pub fn campaign_task_ready(campaign: &Campaign, campaign_task_id: i64) -> bool {
    if campaign.status != CampaignStatus::Published {
        return false;
    }
    campaign
        .proposals
        .iter()
        .find(|proposal| proposal.id == campaign_task_id)
        .is_some_and(|proposal| proposal_ready(campaign, proposal))
}

fn proposal_ready(campaign: &Campaign, proposal: &crate::store::CampaignTask) -> bool {
    if proposal.task_id.is_some() {
        return false;
    }
    for dependency in &proposal.dependencies {
        if campaign_effective_predecessors(campaign, dependency, proposal.repository_id).is_empty()
        {
            return false;
        }
    }
    true
}

/// Every delivered proposal that can stand in for one required dependency key.
///
/// A failed or cancelled required proposal stays in the immutable history. Its
/// verified replacement attempts stand in only after delivery, and only when
/// they satisfy the dependent's own rule: a same-repository predecessor must be
/// merged while a cross-repository predecessor may be `reviewed_pr`.
pub(crate) fn campaign_effective_predecessors<'a>(
    campaign: &'a Campaign,
    key: &str,
    dependent_repository_id: i64,
) -> Vec<&'a crate::store::CampaignTask> {
    let Some(required) = campaign.proposals.iter().find(|candidate| {
        candidate.key == key && (!candidate.corrective || candidate.resolves.is_none())
    }) else {
        return Vec::new();
    };
    std::iter::once(required)
        .chain(
            campaign.proposals.iter().filter(|candidate| {
                candidate.corrective && candidate.resolves.as_deref() == Some(key)
            }),
        )
        .filter(|candidate| match candidate.task_status {
            Some(TaskStatus::Merged) => true,
            Some(TaskStatus::ReviewedPr) => candidate.repository_id != dependent_repository_id,
            _ => false,
        })
        .collect()
}

pub(crate) fn decide_delivery(
    settings: &DeliverySettings,
    snapshot: &DeliveryTaskSnapshot,
) -> Decision {
    let task = &snapshot.task;
    let task_id = task.id;
    if settings.trusted_reviewers.is_empty() {
        return Decision::FailTask {
            task_id,
            failure: "delivery requires at least one trusted reviewer".to_owned(),
        };
    }
    let Some(candidate_sha) = task.candidate_sha.clone() else {
        return Decision::FailTask {
            task_id,
            failure: "delivery task has no verified candidate SHA".to_owned(),
        };
    };
    if !matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision
    ) {
        return Decision::Idle;
    }
    if snapshot.merge_dispatched
        && !snapshot
            .pr
            .as_ref()
            .is_some_and(|pr| pr.merged || pr.state == "closed")
    {
        // The dispatched merge owns the Task until a final merged or closed
        // observation arrives. An open PR, a missing PR, a moved head, or a
        // new review is reversible and cannot start competing work.
        return Decision::Idle;
    }
    let Some(branch) = task.branch.clone() else {
        return Decision::FailTask {
            task_id,
            failure: "delivery task has no stable branch".to_owned(),
        };
    };
    let Some(pr) = &snapshot.pr else {
        if snapshot.campaign_abandoned {
            return Decision::Idle;
        }
        return Decision::StartPublishJob {
            task_id,
            expected_sha: candidate_sha,
        };
    };
    if pr.head_ref != branch {
        return Decision::FailTask {
            task_id,
            failure: format!(
                "pull request #{} head branch {} does not match task branch {branch}",
                pr.number, pr.head_ref
            ),
        };
    }
    if pr.base_branch != settings.base_branch {
        return Decision::FailTask {
            task_id,
            failure: format!(
                "pull request #{} base branch {} does not match configured {}",
                pr.number, pr.base_branch, settings.base_branch
            ),
        };
    }
    if pr.merged {
        if pr.head_sha == candidate_sha && pr.state == "closed" {
            if pr
                .merge_commit_sha
                .as_deref()
                .is_some_and(|sha| !sha.is_empty())
            {
                return Decision::ConfirmMerged { task_id };
            }
            // The next observation may supply the integrated commit. Keep the
            // exact matching merge under observation instead of failing it.
            return Decision::Idle;
        }
        return Decision::FailTask {
            task_id,
            failure: format!(
                "pull request #{} was merged at a head other than the verified candidate",
                pr.number
            ),
        };
    }
    if pr.state != "open" {
        return Decision::FailTask {
            task_id,
            failure: format!(
                "pull request #{} is {} and cannot be delivered",
                pr.number, pr.state
            ),
        };
    }
    let published_remote = task.published_sha.as_deref().unwrap_or(&candidate_sha);
    if pr.head_sha != published_remote && pr.head_sha != candidate_sha {
        // A republication already pushed the verified candidate even when its
        // PR lookup failed before `published_sha` advanced. Accept that exact
        // pending candidate alongside the last recorded published head; any
        // other head is an external commit that needs an explicit adoption
        // decision before Usine may act on it.
        return decide_external_head(snapshot, task_id, &pr.head_sha);
    }
    if snapshot.campaign_abandoned {
        // An abandoned Campaign Task may only observe the outcome of a merge
        // that was already dispatched. It never publishes, repairs, wakes the
        // orchestrator, or dispatches another merge.
        return Decision::Idle;
    }
    if task.published_sha.as_deref() != Some(candidate_sha.as_str()) {
        return Decision::StartPublishJob {
            task_id,
            expected_sha: candidate_sha,
        };
    }
    let reviews = snapshot.reviews_for(&candidate_sha).collect::<Vec<_>>();
    let verdict = review_verdict(reviews.iter().copied(), &settings.trusted_reviewers);
    if verdict.changes_requested {
        let Some(trigger) = latest_unresolved_changes_requested(
            reviews.iter().copied(),
            &settings.trusted_reviewers,
        ) else {
            return Decision::Idle;
        };
        if snapshot
            .repair_attempt(&trigger.sha, trigger.review_id)
            .is_some()
        {
            return Decision::Idle;
        }
        return Decision::StartRepairCodeJob {
            task_id,
            reviewed_sha: trigger.sha.clone(),
            review_id: trigger.review_id,
        };
    }
    // A conflicting merge-authorized pull request cannot become mergeable
    // through another merge attempt. Synchronize it as soon as GitHub reports
    // the conflict, before review waits can strand the candidate on an
    // outdated base. A review-only Task still finishes at its verified head.
    if task.authorization.merge
        && pr.mergeable_state.as_deref() == Some("dirty")
        && is_exact_sha(&pr.base_sha)
    {
        return sync_decision(snapshot, task_id, &candidate_sha, &pr.base_sha);
    }
    if verdict.approved {
        return match selected_check_outcome(settings, snapshot, &candidate_sha) {
            SelectedCheckOutcome::Passed => {
                if !task.authorization.merge {
                    Decision::FinishReviewedPr {
                        task_id,
                        expected_sha: candidate_sha,
                    }
                } else {
                    merge_or_sync(snapshot, task_id, &candidate_sha, pr.number, pr)
                }
            }
            SelectedCheckOutcome::Pending => Decision::Idle,
            SelectedCheckOutcome::Failed(failures) => {
                decide_check_failure(snapshot, task_id, &candidate_sha, &failures)
            }
        };
    }

    // A decision is bound to its exact `(sha, review_id)` and only applies to
    // the newest trusted `COMMENTED` review on the head. A newer unresolved
    // `CHANGES_REQUESTED` was handled above and therefore always takes
    // precedence over an earlier `merge` decision.
    let Some(trigger) = latest_commented(reviews.iter().copied(), &settings.trusted_reviewers)
    else {
        return match selected_check_outcome(settings, snapshot, &candidate_sha) {
            SelectedCheckOutcome::Failed(failures) => {
                decide_check_failure(snapshot, task_id, &candidate_sha, &failures)
            }
            SelectedCheckOutcome::Pending | SelectedCheckOutcome::Passed => Decision::Idle,
        };
    };
    if let Some(decision) = snapshot
        .decisions
        .iter()
        .find(|decision| decision.sha == trigger.sha && decision.review_id == trigger.review_id)
    {
        return match decision.decision {
            TaskDecision::Repair => {
                if snapshot
                    .repair_attempt(&decision.sha, decision.review_id)
                    .is_some()
                {
                    Decision::Idle
                } else {
                    Decision::StartRepairCodeJob {
                        task_id,
                        reviewed_sha: decision.sha.clone(),
                        review_id: decision.review_id,
                    }
                }
            }
            TaskDecision::Merge => match selected_check_outcome(settings, snapshot, &candidate_sha)
            {
                SelectedCheckOutcome::Passed => {
                    if task.authorization.merge {
                        merge_or_sync(snapshot, task_id, &candidate_sha, pr.number, pr)
                    } else {
                        Decision::FinishReviewedPr {
                            task_id,
                            expected_sha: candidate_sha,
                        }
                    }
                }
                SelectedCheckOutcome::Pending => Decision::Idle,
                SelectedCheckOutcome::Failed(failures) => {
                    decide_check_failure(snapshot, task_id, &candidate_sha, &failures)
                }
            },
            // `adopt` is bound to an external head, never to a review. A
            // review-bound row of this kind cannot authorize delivery work.
            TaskDecision::Adopt => Decision::Idle,
        };
    }
    match snapshot.notification(&trigger.sha, trigger.review_id) {
        None => Decision::StartNotifyJob {
            task_id,
            sha: trigger.sha.clone(),
            review_id: trigger.review_id,
        },
        Some(notify) => match notify.status {
            // A failed or interrupted wakeup is durable evidence, not a
            // terminal Task outcome. The store applies the bounded retry
            // backoff before it creates another attempt.
            crate::store::CodeJobStatus::Failed | crate::store::CodeJobStatus::Interrupted => {
                Decision::StartNotifyJob {
                    task_id,
                    sha: trigger.sha.clone(),
                    review_id: trigger.review_id,
                }
            }
            // A delivered review wakeup does not suppress an independent CI
            // failure on the same head. Its wakeup has its own failure
            // identity and is deduplicated separately.
            crate::store::CodeJobStatus::Succeeded => {
                match selected_check_outcome(settings, snapshot, &candidate_sha) {
                    SelectedCheckOutcome::Failed(failures) => {
                        decide_check_failure(snapshot, task_id, &candidate_sha, &failures)
                    }
                    SelectedCheckOutcome::Pending | SelectedCheckOutcome::Passed => Decision::Idle,
                }
            }
            _ => Decision::Idle,
        },
    }
}

/// Pause an externally changed pull-request head until it is explicitly
/// adopted and verified.
///
/// Review, failed-run, and external-head decisions share one durable identity
/// space. An external head is the zero-review, empty-failed-run fact on the
/// observed SHA, so a review or CI reply on another fact never authorizes it.
fn decide_external_head(
    snapshot: &DeliveryTaskSnapshot,
    task_id: i64,
    observed_head: &str,
) -> Decision {
    if !is_exact_sha(observed_head) {
        return Decision::FailTask {
            task_id,
            failure: format!("pull request head {observed_head} is not an exact commit"),
        };
    }
    let adopted = snapshot.decisions.iter().any(|decision| {
        decision.sha == observed_head
            && decision.review_id == 0
            && decision.failed_run_ids.is_empty()
            && decision.decision == TaskDecision::Adopt
    });
    if !adopted {
        return match snapshot.head_change_notification(observed_head) {
            None => Decision::StartAdoptNotifyJob {
                task_id,
                sha: observed_head.to_owned(),
            },
            Some(notify) => match notify.status {
                // A failed or interrupted wakeup is durable evidence, not a
                // terminal Task outcome. The store applies the bounded retry
                // backoff before it creates another attempt.
                crate::store::CodeJobStatus::Failed | crate::store::CodeJobStatus::Interrupted => {
                    Decision::StartAdoptNotifyJob {
                        task_id,
                        sha: observed_head.to_owned(),
                    }
                }
                _ => Decision::Idle,
            },
        };
    }
    match snapshot.adoption_attempt(observed_head) {
        None => Decision::StartAdoptCodeJob {
            task_id,
            sha: observed_head.to_owned(),
        },
        Some(attempt) => match attempt.status {
            crate::store::CodeJobStatus::Running => Decision::Idle,
            // A verifier-only run proves the head but promotes it only while
            // the observed PR head still matches. If the head moved away and
            // later returned, this success never completed adoption and must
            // not strand the Task at Idle with the older candidate.
            crate::store::CodeJobStatus::Succeeded
                if snapshot.task.candidate_sha.as_deref() == Some(observed_head)
                    && snapshot.task.published_sha.as_deref() == Some(observed_head) =>
            {
                Decision::Idle
            }
            crate::store::CodeJobStatus::Succeeded | crate::store::CodeJobStatus::Interrupted => {
                Decision::StartAdoptCodeJob {
                    task_id,
                    sha: observed_head.to_owned(),
                }
            }
            crate::store::CodeJobStatus::Failed | crate::store::CodeJobStatus::Cancelled => {
                Decision::FailTask {
                    task_id,
                    failure: attempt.failure.clone().unwrap_or_else(|| {
                        format!("verifying external head {observed_head} failed")
                    }),
                }
            }
        },
    }
}

/// Merge the exact head, or synchronize it first when the base moved.
///
/// Only merge-authorized Tasks reach this point. A `behind` pull request is
/// still merged normally; synchronization happens only after a rejection the
/// delivery side attributed to the moving base. A generic 405/409 without that
/// evidence remains a terminal merge rejection rather than a sync request.
fn merge_or_sync(
    snapshot: &DeliveryTaskSnapshot,
    task_id: i64,
    candidate_sha: &str,
    pr_number: i64,
    pr: &PullRequestFact,
) -> Decision {
    if !is_exact_sha(&pr.base_sha) {
        return Decision::StartMergeJob {
            task_id,
            expected_sha: candidate_sha.to_owned(),
            pr_number,
        };
    }
    // A `behind` pull request may still merge under GitHub's own rules. Try
    // the ready merge first; only an explicit rejection attributable to the
    // advancing base records the synchronization request handled here.
    if !snapshot.sync_requested(candidate_sha, &pr.base_sha) {
        return Decision::StartMergeJob {
            task_id,
            expected_sha: candidate_sha.to_owned(),
            pr_number,
        };
    }
    sync_decision(snapshot, task_id, candidate_sha, &pr.base_sha)
}

/// Choose the one synchronization step for an exact candidate/base pair.
///
/// The durable `(candidate_sha, base_sha)` attempt is the deduplication key:
/// a running attempt waits, a failed attempt fails closed instead of repeating
/// forever, and an unrelated base update later produces a new key and may sync
/// again only if the merge is still blocked.
fn sync_decision(
    snapshot: &DeliveryTaskSnapshot,
    task_id: i64,
    candidate_sha: &str,
    base_sha: &str,
) -> Decision {
    match snapshot.sync_attempt(candidate_sha, base_sha) {
        None => Decision::StartSyncCodeJob {
            task_id,
            expected_sha: candidate_sha.to_owned(),
            base_sha: base_sha.to_owned(),
        },
        Some(attempt) => match attempt.status {
            crate::store::CodeJobStatus::Running | crate::store::CodeJobStatus::Succeeded => {
                Decision::Idle
            }
            // An interruption leaves the last verified SHA in place. Retrying
            // the same pair is safe because the sync attempt is keyed by
            // candidate and base, and only one running attempt may exist.
            crate::store::CodeJobStatus::Interrupted => Decision::StartSyncCodeJob {
                task_id,
                expected_sha: candidate_sha.to_owned(),
                base_sha: base_sha.to_owned(),
            },
            crate::store::CodeJobStatus::Failed | crate::store::CodeJobStatus::Cancelled => {
                Decision::FailTask {
                    task_id,
                    failure: attempt.failure.clone().unwrap_or_else(|| {
                        format!("synchronizing {candidate_sha} with {base_sha} failed")
                    }),
                }
            }
        },
    }
}

/// Route one terminal selected-check failure through the decision channel.
fn decide_check_failure(
    snapshot: &DeliveryTaskSnapshot,
    task_id: i64,
    sha: &str,
    failures: &[FailedCheck],
) -> Decision {
    let failed_run_ids = failed_run_ids(failures);
    if let Some(decision) = snapshot.decisions.iter().find(|decision| {
        decision.sha == sha && decision.review_id == 0 && decision.failed_run_ids == failed_run_ids
    }) {
        return match decision.decision {
            TaskDecision::Repair => {
                if snapshot.repair_attempt(sha, 0).is_some() {
                    Decision::Idle
                } else {
                    Decision::StartCheckFailureRepairCodeJob {
                        task_id,
                        reviewed_sha: sha.to_owned(),
                        failed_run_ids,
                    }
                }
            }
            // A merge decision cannot override a failed selected check. Keep
            // the exact failure visible until a rerun or repair changes it.
            TaskDecision::Merge => Decision::Idle,
            // Adoption belongs to an external head, not this failed-run set.
            TaskDecision::Adopt => Decision::Idle,
        };
    }
    match snapshot.check_failure_notification(sha, &failed_run_ids) {
        None => Decision::StartCheckFailureNotifyJob {
            task_id,
            sha: sha.to_owned(),
            failed_run_ids,
        },
        Some(notify) => match notify.status {
            crate::store::CodeJobStatus::Failed | crate::store::CodeJobStatus::Interrupted => {
                Decision::StartCheckFailureNotifyJob {
                    task_id,
                    sha: sha.to_owned(),
                    failed_run_ids,
                }
            }
            _ => Decision::Idle,
        },
    }
}

/// Select the newest trusted submitted `COMMENTED` review on the head.
pub fn latest_commented<'a>(
    reviews: impl Iterator<Item = &'a ReviewFact>,
    trusted_reviewers: &[String],
) -> Option<&'a ReviewFact> {
    reviews
        .filter(|review| review.state == "COMMENTED")
        .filter(|review| {
            trusted_reviewers
                .iter()
                .any(|trusted| trusted.eq_ignore_ascii_case(&review.author))
        })
        .max_by(|left, right| {
            left.submitted_at
                .cmp(&right.submitted_at)
                .then_with(|| left.review_id.cmp(&right.review_id))
        })
}

/// One failed attempt among the latest selected checks on a candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedCheck {
    pub name: String,
    pub run_id: i64,
    pub check_suite_id: i64,
    pub conclusion: Option<String>,
}

/// The current outcome of every selected check on one exact SHA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "failures", rename_all = "snake_case")]
pub enum SelectedCheckOutcome {
    /// No selected check has reported yet, or a latest attempt is unfinished.
    Pending,
    /// Every latest selected attempt completed successfully.
    Passed,
    /// At least one latest selected attempt completed with a non-success result.
    Failed(Vec<FailedCheck>),
}

/// Select the latest attempts for each configured check name on the exact head.
/// An empty group means that name has no evidence.
pub(crate) fn selected_checks_by_name<'a>(
    settings: &'a DeliverySettings,
    snapshot: &'a DeliveryTaskSnapshot,
    sha: &'a str,
) -> impl Iterator<Item = impl ExactSizeIterator<Item = &'a CheckFact>> {
    settings.checks.iter().map(move |name| {
        latest_check_results(snapshot.checks_for(sha).filter_map(move |check| {
            (&check.name == name).then_some((check.check_suite_id, check.run_id, check))
        }))
    })
}

/// Classify every selected check by the latest attempt of each source.
///
/// GitHub replaces the check runs of a workflow run when it is rerun, but keeps
/// that run's check suite. Runs are therefore grouped by their check suite and
/// each source is judged by its latest run ID. A rerun supersedes its own
/// earlier failure, while a same-named check from an independent workflow
/// remains a separate source that must pass on its own. A terminal failure in
/// any source is reported even while another source is still pending.
///
/// Without a check suite, a check run ID cannot be paired with another source.
/// Each such ID then stands alone, so one same-named result never supersedes an
/// unrelated one. Refreshing the same ID replaces that ID's own outcome.
pub fn selected_check_outcome(
    settings: &DeliverySettings,
    snapshot: &DeliveryTaskSnapshot,
    sha: &str,
) -> SelectedCheckOutcome {
    let mut pending = false;
    let mut failures = Vec::new();
    for latest in selected_checks_by_name(settings, snapshot, sha) {
        if latest.len() == 0 {
            // Each configured name owns its own evidence. A pass for another
            // name cannot erase one that has never reported.
            pending = true;
        }
        for check in latest {
            if check_passed_parts(&check.status, check.conclusion.as_deref()) {
                continue;
            }
            if check.status.eq_ignore_ascii_case("completed") {
                failures.push(FailedCheck {
                    name: check.name.clone(),
                    run_id: check.run_id,
                    check_suite_id: check.check_suite_id,
                    conclusion: check.conclusion.clone(),
                });
            } else {
                pending = true;
            }
        }
    }
    if !failures.is_empty() {
        failures.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.check_suite_id.cmp(&right.check_suite_id))
                .then_with(|| left.run_id.cmp(&right.run_id))
        });
        SelectedCheckOutcome::Failed(failures)
    } else if pending {
        SelectedCheckOutcome::Pending
    } else {
        SelectedCheckOutcome::Passed
    }
}

/// Whether every selected CI check passed on the exact candidate commit.
pub fn selected_checks_pass(
    settings: &DeliverySettings,
    snapshot: &DeliveryTaskSnapshot,
    sha: &str,
) -> bool {
    selected_check_outcome(settings, snapshot, sha) == SelectedCheckOutcome::Passed
}

/// The sorted, deduplicated run IDs of the current terminal selected failures.
pub fn failed_run_ids(failures: &[FailedCheck]) -> Vec<i64> {
    let mut ids = failures
        .iter()
        .map(|failure| failure.run_id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Judge each distinct source by its latest attempt.
fn latest_check_results<T>(
    checks: impl Iterator<Item = (i64, i64, T)>,
) -> impl ExactSizeIterator<Item = T> {
    let mut latest = std::collections::BTreeMap::new();
    for (check_suite_id, run_id, check) in checks {
        let source = if check_suite_id == 0 {
            (false, run_id)
        } else {
            (true, check_suite_id)
        };
        match latest.get(&source) {
            Some((latest_run, _)) if *latest_run > run_id => {}
            _ => {
                latest.insert(source, (run_id, check));
            }
        }
    }
    latest.into_values().map(|(_, check)| check)
}

fn check_passed_parts(status: &str, conclusion: Option<&str>) -> bool {
    status.eq_ignore_ascii_case("completed")
        && conclusion.is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("success"))
}

/// Trusted review outcome over one exact head SHA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewVerdict {
    pub approved: bool,
    pub changes_requested: bool,
}

/// Aggregate trusted reviews chronologically per reviewer.
///
/// A `DISMISSED` record removes only that specific review; it does not erase
/// unrelated earlier votes. `COMMENTED` never clears an earlier
/// `CHANGES_REQUESTED`; only a later effective `APPROVED` does. Bystanders and
/// reviews on other commits are ignored.
pub fn review_verdict<'a>(
    reviews: impl Iterator<Item = &'a ReviewFact>,
    trusted_reviewers: &[String],
) -> ReviewVerdict {
    let mut by_reviewer: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut ordered = reviews.collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        left.submitted_at
            .cmp(&right.submitted_at)
            .then_with(|| left.review_id.cmp(&right.review_id))
    });
    for review in ordered {
        if !trusted_reviewers
            .iter()
            .any(|trusted| trusted.eq_ignore_ascii_case(&review.author))
        {
            continue;
        }
        let reviewer = review.author.to_ascii_lowercase();
        match review.state.as_str() {
            "APPROVED" => {
                by_reviewer.insert(reviewer, true);
            }
            "CHANGES_REQUESTED" => {
                by_reviewer.insert(reviewer, false);
            }
            // This specific review is no longer effective. Other records from
            // the same reviewer remain as they were.
            "DISMISSED" => {}
            // A later COMMENTED review cannot shadow a prior decision.
            _ => {}
        }
    }
    let (approved, changes_requested) =
        by_reviewer
            .values()
            .fold((false, false), |(approved, changes), approved_vote| {
                if *approved_vote {
                    (true, changes)
                } else {
                    (approved, true)
                }
            });
    ReviewVerdict {
        approved,
        changes_requested,
    }
}

/// Select the latest effective trusted `CHANGES_REQUESTED` review.
///
/// The selected review is the one repair feedback is collected from. When two
/// reviewers both request changes, the newer review wins deterministically and
/// the older one cannot widen the repair brief.
pub fn latest_unresolved_changes_requested<'a>(
    reviews: impl Iterator<Item = &'a ReviewFact>,
    trusted_reviewers: &[String],
) -> Option<&'a ReviewFact> {
    let mut by_reviewer: std::collections::HashMap<String, &'a ReviewFact> =
        std::collections::HashMap::new();
    let mut ordered = reviews.collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        left.submitted_at
            .cmp(&right.submitted_at)
            .then_with(|| left.review_id.cmp(&right.review_id))
    });
    for review in ordered {
        if !trusted_reviewers
            .iter()
            .any(|trusted| trusted.eq_ignore_ascii_case(&review.author))
        {
            continue;
        }
        match review.state.as_str() {
            "APPROVED" | "CHANGES_REQUESTED" => {
                by_reviewer.insert(review.author.to_ascii_lowercase(), review);
            }
            // A specific dismissed record is no longer effective, and a later
            // COMMENTED review cannot shadow an earlier decision.
            _ => {}
        }
    }
    by_reviewer
        .into_values()
        .filter(|review| review.state == "CHANGES_REQUESTED")
        .max_by(|left, right| {
            left.submitted_at
                .cmp(&right.submitted_at)
                .then_with(|| left.review_id.cmp(&right.review_id))
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::{
        Decision, ReviewVerdict, SelectedCheckOutcome, campaign_effective_predecessors,
        campaign_evidence_satisfied, campaign_task_ready, decide, review_verdict,
        selected_check_outcome,
    };
    use crate::store::{
        CampaignStatus, CheckFact, DeliverySettings, DeliveryTaskSnapshot, PullRequestFact,
        QueuedTask, RepositorySnapshot, ReviewFact, Task, TaskAuthorization, TaskStatus,
    };

    const CANDIDATE: &str = "2222222222222222222222222222222222222222";
    const STALE: &str = "3333333333333333333333333333333333333333";
    const BASE: &str = "5555555555555555555555555555555555555555";

    fn snapshot() -> RepositorySnapshot {
        RepositorySnapshot {
            repository_id: 1,
            configured: true,
            author_configured: true,
            cleanup_pending: false,
            queued: vec![QueuedTask {
                id: 7,
                base_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            }],
            delivery: None,
            delivery_tasks: Vec::new(),
            merge_pending: false,
        }
    }

    fn settings() -> DeliverySettings {
        DeliverySettings {
            owner: "owner".to_owned(),
            name: "repository".to_owned(),
            base_branch: "main".to_owned(),
            trusted_reviewers: vec!["compte-rendu".to_owned()],
            checks: vec!["compte-rendu".to_owned()],
            wake_command: None,
            merge_method: Default::default(),
        }
    }

    fn task(merge: bool) -> Task {
        Task {
            id: 7,
            repository_id: 1,
            base_sha: "1111111111111111111111111111111111111111".to_owned(),
            acceptance: Vec::new(),
            status: TaskStatus::Checked,
            candidate_sha: Some(CANDIDATE.to_owned()),
            published_sha: Some(CANDIDATE.to_owned()),
            pr_number: Some(12),
            pr_url: Some("https://example.invalid/pull/12".to_owned()),
            branch: Some("usine/test-namespace/task-7".to_owned()),
            delivery: Some(settings()),
            delivery_pending: true,
            authorization: TaskAuthorization { merge },
            failure: None,
            title: None,
            instructions: None,
            acceptance_checks: Vec::new(),
        }
    }

    fn pr(head: &str, base: &str) -> PullRequestFact {
        PullRequestFact {
            number: 12,
            url: "https://example.invalid/pull/12".to_owned(),
            state: "open".to_owned(),
            head_sha: head.to_owned(),
            head_ref: "usine/test-namespace/task-7".to_owned(),
            base_branch: base.to_owned(),
            base_sha: String::new(),
            mergeable_state: None,
            merged: false,
            merge_commit_sha: None,
        }
    }

    fn review(id: i64, sha: &str, state: &str, author: &str) -> ReviewFact {
        review_at(
            id,
            sha,
            state,
            author,
            Some(&format!("2026-01-01T00:00:{id:02}Z")),
        )
    }

    fn review_at(
        id: i64,
        sha: &str,
        state: &str,
        author: &str,
        submitted_at: Option<&str>,
    ) -> ReviewFact {
        ReviewFact {
            review_id: id,
            sha: sha.to_owned(),
            state: state.to_owned(),
            author: author.to_owned(),
            body: String::new(),
            submitted_at: submitted_at.map(str::to_owned),
        }
    }

    fn check(sha: &str, status: &str, conclusion: Option<&str>) -> CheckFact {
        check_run(1, sha, status, conclusion)
    }

    fn check_run(run_id: i64, sha: &str, status: &str, conclusion: Option<&str>) -> CheckFact {
        check_run_in_suite(0, run_id, sha, status, conclusion)
    }

    fn check_run_in_suite(
        check_suite_id: i64,
        run_id: i64,
        sha: &str,
        status: &str,
        conclusion: Option<&str>,
    ) -> CheckFact {
        CheckFact {
            sha: sha.to_owned(),
            name: "compte-rendu".to_owned(),
            run_id,
            check_suite_id,
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
        }
    }

    fn named_check_run(
        name: &str,
        run_id: i64,
        sha: &str,
        status: &str,
        conclusion: Option<&str>,
    ) -> CheckFact {
        CheckFact {
            name: name.to_owned(),
            ..check_run(run_id, sha, status, conclusion)
        }
    }

    fn approved_snapshot() -> RepositorySnapshot {
        let mut snapshot = snapshot();
        snapshot.queued.clear();
        snapshot.delivery = Some(settings());
        snapshot.delivery_tasks = vec![DeliveryTaskSnapshot {
            task: task(false),
            campaign_abandoned: false,
            merge_dispatched: false,
            pr: Some(pr(CANDIDATE, "main")),
            reviews: vec![review(1, CANDIDATE, "APPROVED", "compte-rendu")],
            review_comments: Vec::new(),
            checks: vec![check(CANDIDATE, "completed", Some("success"))],
            repairs: Vec::new(),
            sync_requests: Vec::new(),
            syncs: Vec::new(),
            adoptions: Vec::new(),
            decisions: Vec::new(),
            notifications: Vec::new(),
        }];
        snapshot
    }

    #[test]
    fn starts_the_oldest_admitted_task() {
        assert_eq!(
            decide(&snapshot()),
            Decision::StartCodeJob { task_id: 7 },
            "the first queued task must start"
        );
    }

    #[test]
    fn a_waiting_pull_request_does_not_block_queued_work() {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.reviews.clear();
        delivery.checks.clear();
        snapshot.queued = vec![
            QueuedTask {
                id: 8,
                base_sha: CANDIDATE.to_owned(),
            },
            QueuedTask {
                id: 9,
                base_sha: CANDIDATE.to_owned(),
            },
        ];
        assert_eq!(decide(&snapshot), Decision::StartCodeJob { task_id: 8 });
        assert_eq!(
            super::decide_all(&snapshot),
            vec![
                Decision::StartCodeJob { task_id: 8 },
                Decision::StartCodeJob { task_id: 9 },
            ],
            "independent admitted Tasks keep their own CodeJob decisions"
        );
    }

    #[test]
    fn only_one_merge_is_selected_per_repository() {
        let mut snapshot = merge_ready_snapshot();
        let mut second = snapshot.delivery_task().expect("task").clone();
        second.task.id = 8;
        second.task.branch = Some("usine/test-namespace/task-8".to_owned());
        second.pr = Some(PullRequestFact {
            number: 13,
            url: "https://example.invalid/pull/13".to_owned(),
            head_ref: "usine/test-namespace/task-8".to_owned(),
            ..second.pr.expect("pull request")
        });
        snapshot.delivery_tasks.push(second);
        assert_eq!(
            super::decide_all(&snapshot),
            vec![Decision::StartMergeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                pr_number: 12,
            }],
            "the next merge waits until the selected merge has an outcome"
        );
        snapshot.merge_pending = true;
        assert!(
            !super::decide_all(&snapshot)
                .iter()
                .any(|decision| matches!(decision, Decision::StartMergeJob { .. })),
            "an uncertain same-repository merge keeps the queue closed"
        );
    }

    #[test]
    fn waits_while_cleanup_is_pending() {
        let mut cleanup = snapshot();
        cleanup.cleanup_pending = true;
        assert_eq!(decide(&cleanup), Decision::Idle);
    }

    #[test]
    fn leaves_unconfigured_repositories_queued() {
        let mut unconfigured = snapshot();
        unconfigured.configured = false;
        assert_eq!(decide(&unconfigured), Decision::Idle);
    }

    #[test]
    fn idles_on_an_empty_queue() {
        let mut empty = snapshot();
        empty.queued.clear();
        assert_eq!(decide(&empty), Decision::Idle);
    }

    #[test]
    fn publishes_a_checked_candidate_once() {
        let mut snapshot = snapshot();
        snapshot.delivery = Some(settings());
        let mut task = task(false);
        task.published_sha = None;
        snapshot.delivery_tasks = vec![DeliveryTaskSnapshot {
            task,
            campaign_abandoned: false,
            merge_dispatched: false,
            pr: None,
            reviews: Vec::new(),
            review_comments: Vec::new(),
            checks: Vec::new(),
            repairs: Vec::new(),
            sync_requests: Vec::new(),
            syncs: Vec::new(),
            adoptions: Vec::new(),
            decisions: Vec::new(),
            notifications: Vec::new(),
        }];
        assert_eq!(
            decide(&snapshot),
            Decision::StartPublishJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned()
            }
        );
    }

    #[test]
    fn missing_trust_blocks_delivery() {
        let mut snapshot = approved_snapshot();
        snapshot
            .delivery_task_mut()
            .expect("delivery task")
            .task
            .delivery
            .as_mut()
            .expect("delivery")
            .trusted_reviewers
            .clear();
        assert!(matches!(
            decide(&snapshot),
            Decision::FailTask { task_id: 7, .. }
        ));
    }

    #[test]
    fn excludes_bystander_approvals() {
        let mut snapshot = approved_snapshot();
        {
            let task = snapshot.delivery_task_mut().expect("task");
            task.reviews = vec![
                review(1, CANDIDATE, "APPROVED", "bystander"),
                review(2, CANDIDATE, "COMMENTED", "compte-rendu"),
            ];
            task.checks.clear();
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                review_id: 2,
            },
            "a bystander approval must not hide the trusted COMMENTED review, \
             and the wakeup does not wait for CI"
        );
    }

    #[test]
    fn ignores_reviews_on_older_commits() {
        let mut snapshot = approved_snapshot();
        let task = snapshot.delivery_task_mut().expect("task");
        task.reviews = vec![review(1, STALE, "APPROVED", "compte-rendu")];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn commented_review_cannot_shadow_changes_requested() {
        let verdict = review_verdict(
            [
                review(1, CANDIDATE, "CHANGES_REQUESTED", "compte-rendu"),
                review(2, CANDIDATE, "COMMENTED", "compte-rendu"),
            ]
            .iter(),
            &["compte-rendu".to_owned()],
        );
        assert_eq!(
            verdict,
            ReviewVerdict {
                approved: false,
                changes_requested: true
            }
        );
    }

    #[test]
    fn bot_login_matches_exactly_without_alias_normalization() {
        let reviews = [
            review(1, CANDIDATE, "APPROVED", "compte-rendu[bot]"),
            review(2, CANDIDATE, "APPROVED", "compte-rendu"),
        ];
        assert_eq!(
            review_verdict(reviews.iter(), &["Compte-Rendu[BOT]".to_owned()]),
            ReviewVerdict {
                approved: true,
                changes_requested: false
            }
        );
        assert_eq!(
            review_verdict(reviews.iter(), &["compte-rendu".to_owned()]),
            ReviewVerdict {
                approved: true,
                changes_requested: false
            },
            "the configured human login matches only the human record"
        );
        let bot_only = [review(1, CANDIDATE, "APPROVED", "compte-rendu[bot]")];
        assert!(!review_verdict(bot_only.iter(), &["compte-rendu".to_owned()]).approved);
        let human_only = [review(2, CANDIDATE, "APPROVED", "compte-rendu")];
        assert!(
            !review_verdict(human_only.iter(), &["Compte-Rendu[BOT]".to_owned()]).approved,
            "a similarly named human must not satisfy the bot login"
        );
    }

    #[test]
    fn draft_review_submitted_later_wins_over_its_older_id() {
        let reviews = [
            review_at(
                1,
                CANDIDATE,
                "CHANGES_REQUESTED",
                "reviewer-a",
                Some("2026-01-01T00:00:02Z"),
            ),
            review_at(
                2,
                CANDIDATE,
                "APPROVED",
                "reviewer-a",
                Some("2026-01-01T00:00:01Z"),
            ),
        ];
        assert_eq!(
            review_verdict(reviews.iter(), &["reviewer-a".to_owned()]),
            ReviewVerdict {
                approved: false,
                changes_requested: true
            }
        );
    }

    #[test]
    fn equal_submission_times_use_review_id_as_tie_breaker() {
        let reviews = [
            review_at(
                1,
                CANDIDATE,
                "APPROVED",
                "reviewer-a",
                Some("2026-01-01T00:00:01Z"),
            ),
            review_at(
                2,
                CANDIDATE,
                "CHANGES_REQUESTED",
                "reviewer-a",
                Some("2026-01-01T00:00:01Z"),
            ),
        ];
        assert_eq!(
            review_verdict(reviews.iter(), &["reviewer-a".to_owned()]),
            ReviewVerdict {
                approved: false,
                changes_requested: true
            }
        );
    }

    #[test]
    fn dismissed_later_approval_does_not_erase_unresolved_changes_requested() {
        let reviews = [
            review(1, CANDIDATE, "CHANGES_REQUESTED", "reviewer-a"),
            review(2, CANDIDATE, "DISMISSED", "reviewer-a"),
            review(3, CANDIDATE, "APPROVED", "reviewer-b"),
        ];
        assert_eq!(
            review_verdict(
                reviews.iter(),
                &["reviewer-a".to_owned(), "reviewer-b".to_owned()]
            ),
            ReviewVerdict {
                approved: true,
                changes_requested: true
            }
        );
    }

    #[test]
    fn dismissed_changes_requested_review_stops_blocking() {
        let reviews = [
            review(1, CANDIDATE, "DISMISSED", "reviewer-a"),
            review(2, CANDIDATE, "APPROVED", "reviewer-b"),
        ];
        assert_eq!(
            review_verdict(
                reviews.iter(),
                &["reviewer-a".to_owned(), "reviewer-b".to_owned()]
            ),
            ReviewVerdict {
                approved: true,
                changes_requested: false
            }
        );
    }

    #[test]
    fn missing_author_keeps_repair_idle_but_allows_verified_delivery() {
        let mut snapshot = approved_snapshot();
        snapshot.author_configured = false;
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            },
            "an already verified Task does not need an author to publish or merge"
        );

        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.reviews = vec![review(1, CANDIDATE, "CHANGES_REQUESTED", "compte-rendu")];
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "a missing author must keep repair queued"
        );
        snapshot.author_configured = true;
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 1,
            }
        );

        let mut queued = super::tests::snapshot();
        queued.author_configured = false;
        assert_eq!(decide(&queued), Decision::Idle);
    }

    #[test]
    fn dismissed_later_approval_still_requests_repair() {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery
            .task
            .delivery
            .as_mut()
            .expect("settings")
            .trusted_reviewers = vec!["reviewer-a".to_owned(), "reviewer-b".to_owned()];
        delivery.reviews = vec![
            review(1, CANDIDATE, "CHANGES_REQUESTED", "reviewer-a"),
            review(2, CANDIDATE, "DISMISSED", "reviewer-a"),
            review(3, CANDIDATE, "APPROVED", "reviewer-b"),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 1,
            }
        );
    }

    #[test]
    fn dismissed_changes_requested_allows_the_remaining_approval() {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery
            .task
            .delivery
            .as_mut()
            .expect("settings")
            .trusted_reviewers = vec!["reviewer-a".to_owned(), "reviewer-b".to_owned()];
        delivery.reviews = vec![
            review(1, CANDIDATE, "DISMISSED", "reviewer-a"),
            review(2, CANDIDATE, "APPROVED", "reviewer-b"),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned()
            }
        );
    }

    #[test]
    fn later_approval_clears_changes_requested() {
        let verdict = review_verdict(
            [
                review(1, CANDIDATE, "CHANGES_REQUESTED", "compte-rendu"),
                review(2, CANDIDATE, "APPROVED", "compte-rendu"),
            ]
            .iter(),
            &["compte-rendu".to_owned()],
        );
        assert_eq!(
            verdict,
            ReviewVerdict {
                approved: true,
                changes_requested: false
            }
        );
    }

    #[test]
    fn pending_review_waits_for_submission() {
        let mut snapshot = approved_snapshot();
        let task = snapshot.delivery_task_mut().expect("task");
        task.reviews = vec![review(1, CANDIDATE, "PENDING", "compte-rendu")];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn pauses_for_a_decision_when_the_remote_head_is_external() {
        let mut snapshot = approved_snapshot();
        let task = snapshot.delivery_task_mut().expect("task");
        task.pr = Some(pr(STALE, "main"));
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptNotifyJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "an external commit must pause the Task instead of killing it"
        );
    }

    #[test]
    fn a_verified_external_head_requires_its_own_wakeup_and_decision() {
        let mut snapshot = approved_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.pr = Some(pr(STALE, "main"));
            delivery.notifications = vec![crate::store::NotifyAttempt {
                sha: STALE.to_owned(),
                review_id: 0,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
        }
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "a successful wakeup waits for the explicit adoption decision"
        );

        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.decisions = vec![crate::store::DecisionFact {
                sha: STALE.to_owned(),
                review_id: 0,
                failed_run_ids: Vec::new(),
                decision: crate::store::TaskDecision::Adopt,
                created_at_ms: 1,
            }];
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptCodeJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "only the exact adopted head may start a verifier-only job"
        );

        snapshot.delivery_task_mut().expect("task").adoptions =
            vec![crate::store::AdoptionAttempt {
                head_sha: STALE.to_owned(),
                status: crate::store::CodeJobStatus::Succeeded,
                failure: None,
            }];
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptCodeJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "a verifier success that never promoted the head must not strand the Task"
        );

        snapshot.delivery_task_mut().expect("task").adoptions =
            vec![crate::store::AdoptionAttempt {
                head_sha: STALE.to_owned(),
                status: crate::store::CodeJobStatus::Failed,
                failure: Some("acceptance check failed".to_owned()),
            }];
        assert!(matches!(
            decide(&snapshot),
            Decision::FailTask { task_id: 7, .. }
        ));
    }

    #[test]
    fn external_head_identity_is_distinct_from_review_and_failed_run_facts() {
        let mut snapshot = approved_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.pr = Some(pr(STALE, "main"));
            delivery.notifications = vec![
                crate::store::NotifyAttempt {
                    sha: STALE.to_owned(),
                    review_id: 5,
                    failed_run_ids: Vec::new(),
                    status: crate::store::CodeJobStatus::Succeeded,
                },
                crate::store::NotifyAttempt {
                    sha: STALE.to_owned(),
                    review_id: 0,
                    failed_run_ids: vec![10],
                    status: crate::store::CodeJobStatus::Succeeded,
                },
            ];
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptNotifyJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "review and failed-run wakeups on the same SHA cannot authorize adoption"
        );

        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.decisions = vec![
                crate::store::DecisionFact {
                    sha: STALE.to_owned(),
                    review_id: 5,
                    failed_run_ids: Vec::new(),
                    decision: crate::store::TaskDecision::Merge,
                    created_at_ms: 1,
                },
                crate::store::DecisionFact {
                    sha: STALE.to_owned(),
                    review_id: 0,
                    failed_run_ids: vec![10],
                    decision: crate::store::TaskDecision::Repair,
                    created_at_ms: 2,
                },
                crate::store::DecisionFact {
                    sha: STALE.to_owned(),
                    review_id: 0,
                    failed_run_ids: vec![10],
                    decision: crate::store::TaskDecision::Adopt,
                    created_at_ms: 3,
                },
            ];
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptNotifyJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "a decision bound to failed runs is not an external-head adoption"
        );

        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.notifications.push(crate::store::NotifyAttempt {
                sha: STALE.to_owned(),
                review_id: 0,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            });
            delivery.decisions.push(crate::store::DecisionFact {
                sha: STALE.to_owned(),
                review_id: 0,
                failed_run_ids: Vec::new(),
                decision: crate::store::TaskDecision::Adopt,
                created_at_ms: 4,
            });
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptCodeJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "the zero-review, empty-failed-run identity owns adoption"
        );
    }

    #[test]
    fn an_external_head_decision_never_applies_to_a_later_head() {
        let mut snapshot = approved_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.pr = Some(pr("4444444444444444444444444444444444444444", "main"));
            delivery.decisions = vec![crate::store::DecisionFact {
                sha: STALE.to_owned(),
                review_id: 0,
                failed_run_ids: Vec::new(),
                decision: crate::store::TaskDecision::Adopt,
                created_at_ms: 1,
            }];
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptNotifyJob {
                task_id: 7,
                sha: "4444444444444444444444444444444444444444".to_owned(),
            }
        );
    }

    #[test]
    fn accepts_only_the_pending_candidate_or_recorded_head_during_republication() {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.task.candidate_sha = Some(CANDIDATE.to_owned());
        delivery.task.published_sha = Some(STALE.to_owned());

        for head in [STALE, CANDIDATE] {
            snapshot.delivery_task_mut().expect("task").pr = Some(pr(head, "main"));
            assert_eq!(
                decide(&snapshot),
                Decision::StartPublishJob {
                    task_id: 7,
                    expected_sha: CANDIDATE.to_owned(),
                },
                "a republication may observe its recorded head or exact pending candidate"
            );
        }

        snapshot.delivery_task_mut().expect("task").pr =
            Some(pr("4444444444444444444444444444444444444444", "main"));
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptNotifyJob {
                task_id: 7,
                sha: "4444444444444444444444444444444444444444".to_owned(),
            },
            "a third head is an external change, not a failed publication"
        );
    }

    #[test]
    fn fails_closed_on_base_branch_mismatch() {
        let mut snapshot = approved_snapshot();
        let task = snapshot.delivery_task_mut().expect("task");
        task.pr = Some(pr(CANDIDATE, "release"));
        assert!(matches!(
            decide(&snapshot),
            Decision::FailTask { task_id: 7, .. }
        ));
    }

    fn merge_ready_snapshot() -> RepositorySnapshot {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").task = task(true);
        snapshot.delivery_task_mut().expect("task").pr = Some(pr(CANDIDATE, "main"));
        snapshot
    }

    fn set_base(snapshot: &mut RepositorySnapshot, state: &str) {
        let pr = snapshot
            .delivery_task_mut()
            .expect("task")
            .pr
            .as_mut()
            .expect("pull request");
        pr.base_sha = BASE.to_owned();
        pr.mergeable_state = Some(state.to_owned());
    }

    #[test]
    fn synchronizes_a_conflicting_head_before_review_waits() {
        let mut snapshot = merge_ready_snapshot();
        set_base(&mut snapshot, "dirty");
        assert_eq!(
            decide(&snapshot),
            Decision::StartSyncCodeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                base_sha: BASE.to_owned(),
            }
        );
    }

    #[test]
    fn a_dirty_review_only_pull_request_finishes_at_its_approved_head() {
        let mut snapshot = approved_snapshot();
        set_base(&mut snapshot, "dirty");
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            },
            "a review-only Task never synchronizes and keeps its approved head"
        );
    }

    #[test]
    fn attempts_a_ready_merge_when_the_base_is_merely_behind() {
        let mut snapshot = merge_ready_snapshot();
        set_base(&mut snapshot, "behind");
        assert_eq!(
            decide(&snapshot),
            Decision::StartMergeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                pr_number: 12,
            },
            "a behind PR may still merge; sync waits for a real rejection"
        );
    }

    #[test]
    fn auto_refuses_rebase_sync_only_when_the_delivery_verdict_requests_it() {
        let mut snapshot = merge_ready_snapshot();
        snapshot
            .delivery_task_mut()
            .unwrap()
            .task
            .delivery
            .as_mut()
            .unwrap()
            .merge_method = crate::store::MergeMethod::Rebase;
        set_base(&mut snapshot, "behind");
        assert!(matches!(decide(&snapshot), Decision::StartMergeJob { .. }));

        let delivery = snapshot.delivery_task_mut().unwrap();
        delivery
            .sync_requests
            .push((CANDIDATE.to_owned(), BASE.to_owned()));
        assert!(matches!(
            super::decide_delivery(delivery.task.delivery.as_ref().unwrap(), delivery),
            Decision::StartSyncCodeJob { .. }
        ));
        assert_eq!(
            decide(&snapshot),
            Decision::RefuseSyncCodeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                base_sha: BASE.to_owned(),
            }
        );
    }

    #[test]
    fn retries_an_interrupted_sync_without_losing_the_verified_candidate() {
        let mut snapshot = merge_ready_snapshot();
        set_base(&mut snapshot, "clean");
        snapshot
            .delivery_task_mut()
            .expect("task")
            .sync_requests
            .push((CANDIDATE.to_owned(), BASE.to_owned()));
        snapshot
            .delivery_task_mut()
            .expect("task")
            .syncs
            .push(crate::store::SyncAttempt {
                candidate_sha: CANDIDATE.to_owned(),
                base_sha: BASE.to_owned(),
                status: crate::store::CodeJobStatus::Interrupted,
                failure: None,
            });
        assert_eq!(
            decide(&snapshot),
            Decision::StartSyncCodeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                base_sha: BASE.to_owned(),
            },
            "an interruption must retry the same verified candidate"
        );
    }

    #[test]
    fn synchronizes_an_explicitly_blocked_merge_once_per_candidate_and_base() {
        let mut snapshot = merge_ready_snapshot();
        set_base(&mut snapshot, "clean");
        snapshot
            .delivery_task_mut()
            .expect("task")
            .sync_requests
            .push((CANDIDATE.to_owned(), BASE.to_owned()));
        assert_eq!(
            decide(&snapshot),
            Decision::StartSyncCodeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                base_sha: BASE.to_owned(),
            }
        );

        let mut attempted = snapshot;
        attempted
            .delivery_task_mut()
            .expect("task")
            .syncs
            .push(crate::store::SyncAttempt {
                candidate_sha: CANDIDATE.to_owned(),
                base_sha: BASE.to_owned(),
                status: crate::store::CodeJobStatus::Failed,
                failure: Some("conflict could not be resolved".to_owned()),
            });
        assert!(matches!(
            decide(&attempted),
            Decision::FailTask { task_id: 7, .. }
        ));
    }

    #[test]
    fn approved_without_merge_authority_releases_reviewed_pr() {
        assert_eq!(
            decide(&approved_snapshot()),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned()
            }
        );
    }

    #[test]
    fn approved_with_merge_authority_and_green_ci_merges_expected_sha() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").task = task(true);
        assert_eq!(
            decide(&snapshot),
            Decision::StartMergeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                pr_number: 12
            }
        );
    }

    #[test]
    fn confirms_an_authorized_pull_request_merged_before_restart() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").task = task(true);
        snapshot.delivery_task_mut().expect("task").pr = Some(PullRequestFact {
            state: "closed".to_owned(),
            merged: true,
            merge_commit_sha: Some(STALE.to_owned()),
            ..pr(CANDIDATE, "main")
        });
        assert_eq!(decide(&snapshot), Decision::ConfirmMerged { task_id: 7 });
    }

    #[test]
    fn confirms_a_matching_external_merge_without_task_merge_authority() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").pr = Some(PullRequestFact {
            state: "closed".to_owned(),
            merged: true,
            merge_commit_sha: Some(STALE.to_owned()),
            ..pr(CANDIDATE, "main")
        });
        assert_eq!(decide(&snapshot), Decision::ConfirmMerged { task_id: 7 });
    }

    #[test]
    fn waits_for_an_integrated_commit_on_a_matching_merge() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").pr = Some(PullRequestFact {
            state: "closed".to_owned(),
            merged: true,
            merge_commit_sha: None,
            ..pr(CANDIDATE, "main")
        });
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn a_dispatched_merge_waits_for_its_definitive_outcome() {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.task = task(true);
        delivery.merge_dispatched = true;
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "an open dispatched merge cannot start another merge"
        );

        snapshot.delivery_task_mut().expect("task").reviews =
            vec![review(2, CANDIDATE, "CHANGES_REQUESTED", "compte-rendu")];
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "a review arriving before settlement cannot start repair"
        );

        snapshot.delivery_task_mut().expect("task").pr = Some(PullRequestFact {
            state: "closed".to_owned(),
            merged: true,
            merge_commit_sha: Some(STALE.to_owned()),
            ..pr(CANDIDATE, "main")
        });
        assert_eq!(
            decide(&snapshot),
            Decision::ConfirmMerged { task_id: 7 },
            "the matching definitive merge still settles"
        );
    }

    #[test]
    fn refuses_an_external_merge_at_a_head_other_than_the_candidate() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").pr = Some(PullRequestFact {
            state: "closed".to_owned(),
            merged: true,
            merge_commit_sha: None,
            head_sha: STALE.to_owned(),
            ..pr(CANDIDATE, "main")
        });
        assert!(matches!(
            decide(&snapshot),
            Decision::FailTask { task_id: 7, .. }
        ));
    }

    #[test]
    fn refuses_a_closed_unmerged_pull_request() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").pr = Some(PullRequestFact {
            state: "closed".to_owned(),
            merged: false,
            merge_commit_sha: None,
            ..pr(CANDIDATE, "main")
        });
        assert!(matches!(
            decide(&snapshot),
            Decision::FailTask { task_id: 7, .. }
        ));
    }

    #[test]
    fn latest_success_clears_an_earlier_failed_run_in_the_same_workflow() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("failure")),
            check_run_in_suite(100, 11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            }
        );
    }

    #[test]
    fn latest_failure_blocks_after_an_earlier_success_in_the_same_workflow() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("success")),
            check_run_in_suite(100, 11, CANDIDATE, "completed", Some("failure")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![11],
            }
        );
    }

    #[test]
    fn latest_pending_run_waits_after_an_earlier_success_in_the_same_workflow() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("success")),
            check_run_in_suite(100, 11, CANDIDATE, "in_progress", None),
        ];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn a_later_success_in_another_workflow_does_not_clear_a_failed_one() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("failure")),
            check_run_in_suite(200, 11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            }
        );
    }

    #[test]
    fn a_later_success_in_another_workflow_does_not_clear_a_pending_one() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "in_progress", None),
            check_run_in_suite(200, 11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn legitimate_same_name_sources_each_need_their_latest_attempt_to_pass() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("failure")),
            check_run_in_suite(100, 12, CANDIDATE, "completed", Some("success")),
            check_run_in_suite(200, 11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            }
        );
    }

    #[test]
    fn a_missing_source_never_lets_one_check_id_clear_another() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run(10, CANDIDATE, "completed", Some("failure")),
            check_run(11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            }
        );
    }

    #[test]
    fn a_missing_source_does_not_hide_a_pending_check_behind_a_later_success() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run(10, CANDIDATE, "in_progress", None),
            check_run(11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn refreshing_the_same_legacy_check_id_replaces_its_outcome() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run(10, CANDIDATE, "completed", Some("failure")),
            check_run(10, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            }
        );
    }

    #[test]
    fn green_ci_alone_never_clears_delivery() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").reviews.clear();
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn approved_with_failing_ci_routes_the_terminal_failure_and_pending_ci_waits() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks =
            vec![check(CANDIDATE, "completed", Some("failure"))];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![1],
            }
        );
        for checks in [vec![check(CANDIDATE, "in_progress", None)], Vec::new()] {
            let mut snapshot = approved_snapshot();
            snapshot.delivery_task_mut().expect("task").checks = checks;
            assert_eq!(decide(&snapshot), Decision::Idle);
        }
    }

    fn changes_requested_snapshot(reviews: Vec<ReviewFact>) -> RepositorySnapshot {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.reviews = reviews;
        delivery.checks.clear();
        snapshot
    }

    #[test]
    fn starts_one_repair_for_the_triggering_changes_requested_review() {
        let snapshot = changes_requested_snapshot(vec![review(
            5,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "compte-rendu",
        )]);
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 5,
            }
        );
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 5,
            },
            "unchanged facts must converge on the same repair"
        );
    }

    #[test]
    fn an_abandoned_campaign_task_only_observes_its_delivery_outcome() {
        let mut review_snapshot = changes_requested_snapshot(vec![review(
            5,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "compte-rendu",
        )]);
        review_snapshot
            .delivery_task_mut()
            .expect("task")
            .campaign_abandoned = true;
        assert_eq!(
            decide(&review_snapshot),
            Decision::Idle,
            "a later review must not repair or publish abandoned Campaign work"
        );

        let mut unpublished = changes_requested_snapshot(Vec::new());
        unpublished
            .delivery_task_mut()
            .expect("task")
            .campaign_abandoned = true;
        unpublished.delivery_task_mut().expect("task").pr = None;
        unpublished
            .delivery_task_mut()
            .expect("task")
            .task
            .published_sha = None;
        assert_eq!(
            decide(&unpublished),
            Decision::Idle,
            "an abandoned Campaign Task must not start a publication"
        );

        let mut merged = approved_snapshot();
        {
            let delivery = merged.delivery_task_mut().expect("task");
            delivery.campaign_abandoned = true;
            delivery.task.authorization.merge = true;
            delivery.pr = Some(pr(CANDIDATE, "main"));
            let pull = delivery.pr.as_mut().expect("pull request");
            pull.state = "closed".to_owned();
            pull.merged = true;
            pull.merge_commit_sha = Some(STALE.to_owned());
        }
        assert_eq!(
            decide(&merged),
            Decision::ConfirmMerged { task_id: 7 },
            "a dispatched merge outcome remains observable"
        );
    }

    #[test]
    fn deduplicates_a_repair_for_the_same_sha_and_review() {
        let mut snapshot = changes_requested_snapshot(vec![review(
            5,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "compte-rendu",
        )]);
        snapshot.delivery_task_mut().expect("task").repairs = vec![crate::store::RepairAttempt {
            source_sha: CANDIDATE.to_owned(),
            review_id: 5,
            status: crate::store::CodeJobStatus::Succeeded,
        }];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn a_different_review_on_the_same_head_starts_its_own_repair() {
        let mut snapshot = changes_requested_snapshot(vec![review(
            6,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "compte-rendu",
        )]);
        snapshot.delivery_task_mut().expect("task").repairs = vec![crate::store::RepairAttempt {
            source_sha: CANDIDATE.to_owned(),
            review_id: 5,
            status: crate::store::CodeJobStatus::Succeeded,
        }];
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 6,
            }
        );
    }

    #[test]
    fn repair_uses_the_newest_unresolved_changes_requested_review() {
        let snapshot = changes_requested_snapshot(vec![
            review_at(
                5,
                CANDIDATE,
                "CHANGES_REQUESTED",
                "reviewer-a",
                Some("2026-01-01T00:00:05Z"),
            ),
            review_at(
                6,
                CANDIDATE,
                "CHANGES_REQUESTED",
                "reviewer-b",
                Some("2026-01-01T00:00:06Z"),
            ),
        ]);
        let mut snapshot = snapshot;
        snapshot
            .delivery_task_mut()
            .expect("task")
            .task
            .delivery
            .as_mut()
            .expect("settings")
            .trusted_reviewers = vec!["reviewer-a".to_owned(), "reviewer-b".to_owned()];
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 6,
            }
        );
    }

    #[test]
    fn untrusted_changes_requested_does_not_start_a_repair() {
        let snapshot = changes_requested_snapshot(vec![review(
            5,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "bystander",
        )]);
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn changes_requested_on_an_older_sha_does_not_start_a_repair() {
        let snapshot =
            changes_requested_snapshot(vec![review(5, STALE, "CHANGES_REQUESTED", "compte-rendu")]);
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn an_external_head_pauses_before_repairing_a_changes_requested_review() {
        let mut snapshot = changes_requested_snapshot(vec![review(
            5,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "compte-rendu",
        )]);
        snapshot.delivery_task_mut().expect("task").pr = Some(pr(STALE, "main"));
        assert_eq!(
            decide(&snapshot),
            Decision::StartAdoptNotifyJob {
                task_id: 7,
                sha: STALE.to_owned(),
            },
            "repair must wait until the externally changed head is adopted"
        );
    }

    fn check_failure_snapshot(checks: Vec<CheckFact>) -> RepositorySnapshot {
        let mut snapshot = changes_requested_snapshot(Vec::new());
        snapshot.delivery_task_mut().expect("task").checks = checks;
        snapshot
    }

    #[test]
    fn a_terminal_selected_check_failure_requests_one_wakeup() {
        let snapshot =
            check_failure_snapshot(vec![check_run(10, CANDIDATE, "completed", Some("failure"))]);
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            }
        );
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            },
            "unchanged failure facts converge on the same wakeup"
        );
    }

    #[test]
    fn pending_latest_checks_keep_waiting_without_a_failure_wakeup() {
        let snapshot = check_failure_snapshot(vec![check_run(10, CANDIDATE, "in_progress", None)]);
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn every_configured_check_name_keeps_its_own_latest_evidence() {
        let mut snapshot = check_failure_snapshot(vec![named_check_run(
            "first",
            10,
            CANDIDATE,
            "completed",
            Some("success"),
        )]);
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.task.delivery.as_mut().expect("settings").checks =
            vec!["first".to_owned(), "second".to_owned()];
        assert_eq!(
            selected_check_outcome(
                delivery.task.delivery.as_ref().expect("settings"),
                delivery,
                CANDIDATE
            ),
            SelectedCheckOutcome::Pending,
            "a passing first check cannot erase a second name that never reported"
        );

        snapshot.delivery_task_mut().expect("task").checks = vec![
            named_check_run("first", 10, CANDIDATE, "completed", Some("success")),
            named_check_run("second", 11, CANDIDATE, "completed", Some("success")),
        ];
        let delivery = snapshot.delivery_task().expect("task");
        assert_eq!(
            selected_check_outcome(
                delivery.task.delivery.as_ref().expect("settings"),
                delivery,
                CANDIDATE
            ),
            SelectedCheckOutcome::Passed
        );
    }

    #[test]
    fn no_configured_checks_keep_the_original_passing_delivery_rule() {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery
            .task
            .delivery
            .as_mut()
            .expect("settings")
            .checks
            .clear();
        delivery.checks.clear();
        assert_eq!(
            selected_check_outcome(
                delivery.task.delivery.as_ref().expect("settings"),
                delivery,
                CANDIDATE
            ),
            SelectedCheckOutcome::Passed,
            "an empty selected-check list was always satisfied"
        );
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            }
        );
    }

    #[test]
    fn a_delivered_review_wakeup_does_not_suppress_a_later_ci_failure() {
        let mut snapshot = commented_snapshot();
        snapshot.delivery_task_mut().expect("task").notifications =
            vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 5,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "the review reply is still pending while CI has not reported"
        );

        snapshot.delivery_task_mut().expect("task").checks =
            vec![check_run(10, CANDIDATE, "completed", Some("failure"))];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            },
            "the independent CI failure gets its own wakeup without a review reply"
        );

        snapshot
            .delivery_task_mut()
            .expect("task")
            .notifications
            .push(crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 0,
                failed_run_ids: vec![10],
                status: crate::store::CodeJobStatus::Succeeded,
            });
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "each delivered trigger identity is deduplicated independently"
        );
    }

    #[test]
    fn a_successful_rerun_resumes_the_approved_delivery() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("failure")),
            check_run_in_suite(100, 11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
            },
            "the latest run of the same workflow supersedes its failure"
        );
    }

    #[test]
    fn an_independent_workflow_failure_is_not_cleared_by_a_later_success() {
        let mut snapshot = approved_snapshot();
        snapshot.delivery_task_mut().expect("task").checks = vec![
            check_run_in_suite(100, 10, CANDIDATE, "completed", Some("failure")),
            check_run_in_suite(200, 11, CANDIDATE, "completed", Some("success")),
        ];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            }
        );
    }

    #[test]
    fn a_successful_rerun_does_not_reuse_an_older_failure_wakeup() {
        let mut snapshot =
            check_failure_snapshot(vec![check_run(10, CANDIDATE, "completed", Some("failure"))]);
        snapshot.delivery_task_mut().expect("task").notifications =
            vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 0,
                failed_run_ids: vec![10],
                status: crate::store::CodeJobStatus::Succeeded,
            }];
        assert_eq!(decide(&snapshot), Decision::Idle);
        snapshot.delivery_task_mut().expect("task").checks =
            vec![check_run(11, CANDIDATE, "completed", Some("failure"))];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![11],
            },
            "a new failed run identity needs its own wakeup"
        );
    }

    #[test]
    fn a_check_failure_repair_decision_starts_one_repair() {
        let mut snapshot =
            check_failure_snapshot(vec![check_run(10, CANDIDATE, "completed", Some("failure"))]);
        snapshot.delivery_task_mut().expect("task").decisions = vec![crate::store::DecisionFact {
            sha: CANDIDATE.to_owned(),
            review_id: 0,
            failed_run_ids: vec![10],
            decision: crate::store::TaskDecision::Repair,
            created_at_ms: 1,
        }];
        assert_eq!(
            decide(&snapshot),
            Decision::StartCheckFailureRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                failed_run_ids: vec![10],
            }
        );
        snapshot.delivery_task_mut().expect("task").repairs = vec![crate::store::RepairAttempt {
            source_sha: CANDIDATE.to_owned(),
            review_id: 0,
            status: crate::store::CodeJobStatus::Succeeded,
        }];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    fn commented_snapshot() -> RepositorySnapshot {
        let mut snapshot = approved_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.reviews = vec![review(5, CANDIDATE, "COMMENTED", "compte-rendu")];
        delivery.checks.clear();
        snapshot
    }

    fn decision(
        review_id: i64,
        decision: crate::store::TaskDecision,
    ) -> crate::store::DecisionFact {
        crate::store::DecisionFact {
            sha: CANDIDATE.to_owned(),
            review_id,
            failed_run_ids: Vec::new(),
            decision,
            created_at_ms: 1,
        }
    }

    #[test]
    fn commented_only_requests_one_orchestrator_wakeup() {
        let snapshot = commented_snapshot();
        assert_eq!(
            decide(&snapshot),
            Decision::StartNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                review_id: 5,
            }
        );
        assert_eq!(
            decide(&snapshot),
            Decision::StartNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                review_id: 5,
            },
            "unchanged facts converge on the same wakeup"
        );
    }

    #[test]
    fn a_completed_wakeup_waits_for_the_orchestrator_decision() {
        let mut snapshot = commented_snapshot();
        snapshot.delivery_task_mut().expect("task").notifications =
            vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 5,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    #[test]
    fn failed_or_interrupted_wakeups_are_retried_without_failing_the_task() {
        for status in [
            crate::store::CodeJobStatus::Failed,
            crate::store::CodeJobStatus::Interrupted,
        ] {
            let mut snapshot = commented_snapshot();
            snapshot.delivery_task_mut().expect("task").notifications =
                vec![crate::store::NotifyAttempt {
                    sha: CANDIDATE.to_owned(),
                    review_id: 5,
                    failed_run_ids: Vec::new(),
                    status,
                }];
            assert_eq!(
                decide(&snapshot),
                Decision::StartNotifyJob {
                    task_id: 7,
                    sha: CANDIDATE.to_owned(),
                    review_id: 5,
                },
                "{status:?} must preserve the verified PR and retry the wakeup"
            );
        }
    }

    #[test]
    fn a_repair_decision_starts_a_repair_for_the_commented_review() {
        let mut snapshot = commented_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.decisions = vec![decision(5, crate::store::TaskDecision::Repair)];
        delivery.notifications = vec![crate::store::NotifyAttempt {
            sha: CANDIDATE.to_owned(),
            review_id: 5,
            failed_run_ids: Vec::new(),
            status: crate::store::CodeJobStatus::Succeeded,
        }];
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 5,
            }
        );
    }

    #[test]
    fn a_merge_decision_still_enforces_merge_authority() {
        let mut snapshot = commented_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.decisions = vec![decision(5, crate::store::TaskDecision::Merge)];
            delivery.notifications = vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 5,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
        }
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "a merge decision still waits for selected checks"
        );
        snapshot.delivery_task_mut().expect("task").checks =
            vec![check(CANDIDATE, "completed", Some("success"))];
        assert_eq!(
            decide(&snapshot),
            Decision::FinishReviewedPr {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned()
            },
            "a merge decision cannot grant merge authority"
        );
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.task = task(true);
            delivery.task.candidate_sha = Some(CANDIDATE.to_owned());
            delivery.task.published_sha = Some(CANDIDATE.to_owned());
            delivery.task.branch = Some("usine/test-namespace/task-7".to_owned());
            delivery.task.pr_number = Some(12);
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartMergeJob {
                task_id: 7,
                expected_sha: CANDIDATE.to_owned(),
                pr_number: 12
            }
        );
    }

    #[test]
    fn a_merge_decision_waits_for_selected_checks() {
        let mut snapshot = commented_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.task = task(true);
            delivery.task.candidate_sha = Some(CANDIDATE.to_owned());
            delivery.task.published_sha = Some(CANDIDATE.to_owned());
            delivery.task.branch = Some("usine/test-namespace/task-7".to_owned());
            delivery.task.pr_number = Some(12);
            delivery.decisions = vec![decision(5, crate::store::TaskDecision::Merge)];
            delivery.notifications = vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 5,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
        }
        assert_eq!(decide(&snapshot), Decision::Idle);
        snapshot.delivery_task_mut().expect("task").checks =
            vec![check(CANDIDATE, "completed", Some("success"))];
        assert!(matches!(
            decide(&snapshot),
            Decision::StartMergeJob { task_id: 7, .. }
        ));
    }

    #[test]
    fn a_newer_changes_requested_overrides_an_earlier_merge_decision() {
        let mut snapshot = commented_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.decisions = vec![decision(5, crate::store::TaskDecision::Merge)];
        delivery.notifications = vec![crate::store::NotifyAttempt {
            sha: CANDIDATE.to_owned(),
            review_id: 5,
            failed_run_ids: Vec::new(),
            status: crate::store::CodeJobStatus::Succeeded,
        }];
        delivery.checks = vec![check(CANDIDATE, "completed", Some("success"))];
        delivery.reviews.push(review_at(
            6,
            CANDIDATE,
            "CHANGES_REQUESTED",
            "compte-rendu",
            Some("2026-01-02T00:00:00Z"),
        ));
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 6,
            },
            "a newer unresolved CHANGES_REQUESTED must block the merge decision"
        );
    }

    #[test]
    fn changes_requested_while_awaiting_decision_starts_a_repair() {
        let mut snapshot = commented_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.task.status = TaskStatus::AwaitingDecision;
            delivery.notifications = vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 5,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
            delivery.reviews.push(review_at(
                6,
                CANDIDATE,
                "CHANGES_REQUESTED",
                "compte-rendu",
                Some("2026-01-02T00:00:00Z"),
            ));
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartRepairCodeJob {
                task_id: 7,
                reviewed_sha: CANDIDATE.to_owned(),
                review_id: 6,
            },
            "a newer CHANGES_REQUESTED must not wait for a COMMENTED decision"
        );
    }

    #[test]
    fn a_newer_commented_review_requires_its_own_wakeup_and_decision() {
        let mut snapshot = commented_snapshot();
        {
            let delivery = snapshot.delivery_task_mut().expect("task");
            delivery.decisions = vec![decision(5, crate::store::TaskDecision::Merge)];
            delivery.notifications = vec![crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 5,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            }];
            delivery.checks = vec![check(CANDIDATE, "completed", Some("success"))];
            delivery.reviews.push(review_at(
                6,
                CANDIDATE,
                "COMMENTED",
                "compte-rendu",
                Some("2026-01-02T00:00:00Z"),
            ));
        }
        assert_eq!(
            decide(&snapshot),
            Decision::StartNotifyJob {
                task_id: 7,
                sha: CANDIDATE.to_owned(),
                review_id: 6,
            },
            "a decision for an older review cannot clear a newer COMMENTED review"
        );
        snapshot
            .delivery_task_mut()
            .expect("task")
            .notifications
            .push(crate::store::NotifyAttempt {
                sha: CANDIDATE.to_owned(),
                review_id: 6,
                failed_run_ids: Vec::new(),
                status: crate::store::CodeJobStatus::Succeeded,
            });
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "the newer review still needs its own decision"
        );
    }

    #[test]
    fn a_decision_bound_to_another_sha_does_not_apply() {
        let mut snapshot = commented_snapshot();
        let delivery = snapshot.delivery_task_mut().expect("task");
        delivery.decisions = vec![crate::store::DecisionFact {
            sha: STALE.to_owned(),
            review_id: 5,
            failed_run_ids: Vec::new(),
            decision: crate::store::TaskDecision::Merge,
            created_at_ms: 1,
        }];
        delivery.notifications = vec![crate::store::NotifyAttempt {
            sha: CANDIDATE.to_owned(),
            review_id: 5,
            failed_run_ids: Vec::new(),
            status: crate::store::CodeJobStatus::Succeeded,
        }];
        delivery.checks = vec![check(CANDIDATE, "completed", Some("success"))];
        assert_eq!(
            decide(&snapshot),
            Decision::Idle,
            "the stale decision is ignored and the exact head is already notified"
        );
    }

    #[test]
    fn untrusted_or_stale_commented_reviews_never_wake_the_orchestrator() {
        let mut snapshot = commented_snapshot();
        snapshot.delivery_task_mut().expect("task").reviews =
            vec![review(5, CANDIDATE, "COMMENTED", "bystander")];
        assert_eq!(decide(&snapshot), Decision::Idle);

        snapshot.delivery_task_mut().expect("task").reviews =
            vec![review(5, STALE, "COMMENTED", "compte-rendu")];
        assert_eq!(decide(&snapshot), Decision::Idle);
    }

    fn campaign_proposal(
        id: i64,
        key: &str,
        repository_id: i64,
        status: Option<TaskStatus>,
        dependencies: Vec<&str>,
    ) -> crate::store::CampaignTask {
        crate::store::CampaignTask {
            id,
            key: key.to_owned(),
            repository_id,
            base_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            acceptance: Vec::new(),
            authorization: TaskAuthorization { merge: false },
            dependencies: dependencies.into_iter().map(str::to_owned).collect(),
            corrective: false,
            resolves: None,
            assessment_trigger: None,
            task_id: status.map(|_| id + 100),
            task_status: status,
            task_candidate_sha: status
                .map(|_| "0123456789abcdef0123456789abcdef01234567".to_owned()),
            task_failure: None,
            delivery_configured: false,
            delivery_base_branch: None,
            required_checks: Vec::new(),
            delivery: None,
            checks: Vec::new(),
            head_checks: Vec::new(),
            title: None,
            instructions: None,
            acceptance_checks: Vec::new(),
        }
    }

    fn campaign(proposals: Vec<crate::store::CampaignTask>) -> crate::store::Campaign {
        crate::store::Campaign {
            id: 1,
            repository_id: 1,
            anchor_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            goal: "ship the campaign".to_owned(),
            status: CampaignStatus::Published,
            created_at_ms: 1,
            checkpoints: Vec::new(),
            assessment: None,
            notifications: Vec::new(),
            proposals,
        }
    }

    #[test]
    fn a_verified_correction_resolves_only_its_own_failed_proposal() {
        let failed = || campaign_proposal(1, "root", 1, Some(TaskStatus::Failed), Vec::new());
        let correction = |id: i64, key: &str, resolves: &str| {
            let mut proposal = campaign_proposal(id, key, 1, Some(TaskStatus::Checked), Vec::new());
            proposal.corrective = true;
            proposal.resolves = Some(resolves.to_owned());
            proposal
        };
        let partially_corrected = campaign(vec![
            failed(),
            campaign_proposal(2, "other", 1, Some(TaskStatus::Failed), Vec::new()),
            correction(3, "fix-root", "root"),
        ]);
        assert!(
            !campaign_evidence_satisfied(&partially_corrected),
            "an unrelated failed proposal must not be excused"
        );

        let mut failed_attempt = campaign_proposal(
            5,
            "failed-root-attempt",
            1,
            Some(TaskStatus::Failed),
            Vec::new(),
        );
        failed_attempt.corrective = true;
        failed_attempt.resolves = Some("root".to_owned());
        let campaign = campaign(vec![
            failed(),
            campaign_proposal(2, "other", 1, Some(TaskStatus::Failed), Vec::new()),
            correction(3, "fix-root", "root"),
            correction(4, "fix-other", "other"),
            failed_attempt,
        ]);
        assert!(
            campaign_evidence_satisfied(&campaign),
            "a failed attempt does not block a later verified correction of the same gap"
        );
    }

    #[test]
    fn a_campaign_check_is_judged_per_workflow_by_latest_attempt() {
        use crate::store::{CampaignDeliveryEvidence, NotifyHeadCheck};

        let head_check = |check_suite_id: i64,
                          run_id: i64,
                          status: &str,
                          conclusion: Option<&str>| NotifyHeadCheck {
            name: "compte-rendu".to_owned(),
            run_id,
            check_suite_id,
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
        };
        let delivered = |head_checks| {
            let mut proposal =
                campaign_proposal(1, "root", 1, Some(TaskStatus::Merged), Vec::new());
            let candidate = proposal.task_candidate_sha.clone().expect("candidate");
            proposal.delivery_configured = true;
            proposal.delivery_base_branch = Some("main".to_owned());
            proposal.required_checks = vec!["compte-rendu".to_owned()];
            proposal.delivery = Some(CampaignDeliveryEvidence {
                branch: Some("usine/test-namespace/task-7".to_owned()),
                published_sha: Some(candidate.clone()),
                pr_number: Some(9),
                pr_url: Some("https://example.invalid/pull/9".to_owned()),
                pr_state: Some("closed".to_owned()),
                pr_head_sha: Some(candidate.clone()),
                pr_head_ref: Some("usine/test-namespace/task-7".to_owned()),
                pr_base_branch: Some("main".to_owned()),
                pr_merged: true,
            });
            proposal.head_checks = head_checks;
            campaign(vec![proposal])
        };

        assert!(campaign_evidence_satisfied(&delivered(vec![
            head_check(100, 10, "completed", Some("failure")),
            head_check(100, 11, "completed", Some("success")),
        ])));
        assert!(!campaign_evidence_satisfied(&delivered(vec![
            head_check(100, 10, "completed", Some("success")),
            head_check(100, 11, "completed", Some("failure")),
        ])));
        assert!(!campaign_evidence_satisfied(&delivered(vec![
            head_check(100, 10, "completed", Some("success")),
            head_check(100, 11, "in_progress", None),
        ])));
        assert!(!campaign_evidence_satisfied(&delivered(vec![
            head_check(100, 10, "completed", Some("failure")),
            head_check(200, 11, "completed", Some("success")),
        ])));
        assert!(!campaign_evidence_satisfied(&delivered(vec![
            head_check(100, 10, "in_progress", None),
            head_check(200, 11, "completed", Some("success")),
        ])));
        assert!(!campaign_evidence_satisfied(&delivered(vec![
            head_check(0, 10, "completed", Some("failure")),
            head_check(0, 11, "completed", Some("success")),
        ])));
        assert!(campaign_evidence_satisfied(&delivered(vec![
            head_check(0, 10, "completed", Some("failure")),
            head_check(0, 10, "completed", Some("success")),
        ])));

        let mut missing = delivered(vec![head_check(0, 10, "completed", Some("success"))]);
        missing.proposals[0]
            .required_checks
            .push("never-reported".to_owned());
        assert!(
            !campaign_evidence_satisfied(&missing),
            "a passing check cannot erase another configured name"
        );

        let mut no_checks = delivered(Vec::new());
        no_checks.proposals[0].required_checks.clear();
        assert!(
            campaign_evidence_satisfied(&no_checks),
            "an empty required-check list matches delivery's satisfied rule"
        );
    }

    #[test]
    fn a_merged_correction_is_not_shadowed_by_an_earlier_reviewed_pr() {
        let failed = || {
            let mut proposal =
                campaign_proposal(1, "root", 1, Some(TaskStatus::Failed), Vec::new());
            proposal.task_candidate_sha = None;
            proposal
        };
        let correction = |id: i64, key: &str, status: TaskStatus| {
            let mut proposal = campaign_proposal(id, key, 1, Some(status), Vec::new());
            proposal.corrective = true;
            proposal.resolves = Some("root".to_owned());
            proposal
        };
        let child = campaign_proposal(4, "child", 1, None, vec!["root"]);
        let campaign = campaign(vec![
            failed(),
            correction(2, "reviewed-fix", TaskStatus::ReviewedPr),
            correction(3, "merged-fix", TaskStatus::Merged),
            child,
        ]);
        assert!(campaign_task_ready(&campaign, 4));
        let selected = campaign_effective_predecessors(&campaign, "root", 1)
            .into_iter()
            .map(|proposal| proposal.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            selected,
            vec!["merged-fix"],
            "a same-repository dependent must use the merged correction"
        );
    }

    #[test]
    fn campaign_releases_a_root_proposal_once() {
        let campaign = campaign(vec![campaign_proposal(1, "root", 1, None, Vec::new())]);
        assert!(campaign_task_ready(&campaign, 1));
    }

    #[test]
    fn a_released_campaign_proposal_is_not_released_twice() {
        let campaign = campaign(vec![campaign_proposal(
            1,
            "root",
            1,
            Some(TaskStatus::Admitted),
            Vec::new(),
        )]);
        assert!(!campaign_task_ready(&campaign, 1));
    }

    #[test]
    fn a_same_repository_predecessor_must_be_merged() {
        for status in [
            TaskStatus::Admitted,
            TaskStatus::Checked,
            TaskStatus::AwaitingDecision,
            TaskStatus::ReviewedPr,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ] {
            let campaign = campaign(vec![
                campaign_proposal(1, "before", 1, Some(status), Vec::new()),
                campaign_proposal(2, "after", 1, None, vec!["before"]),
            ]);
            assert!(
                !campaign_task_ready(&campaign, 2),
                "{status:?} must not release a same-repository dependent"
            );
        }
        let campaign = campaign(vec![
            campaign_proposal(1, "before", 1, Some(TaskStatus::Merged), Vec::new()),
            campaign_proposal(2, "after", 1, None, vec!["before"]),
        ]);
        assert!(campaign_task_ready(&campaign, 2));
    }

    #[test]
    fn a_cross_repository_predecessor_releases_at_reviewed_pr_or_merged() {
        let reviewed = campaign(vec![
            campaign_proposal(1, "before", 1, Some(TaskStatus::ReviewedPr), Vec::new()),
            campaign_proposal(2, "after", 2, None, vec!["before"]),
        ]);
        assert!(campaign_task_ready(&reviewed, 2));

        let merged = campaign(vec![
            campaign_proposal(1, "before", 1, Some(TaskStatus::Merged), Vec::new()),
            campaign_proposal(2, "after", 2, None, vec!["before"]),
        ]);
        assert!(campaign_task_ready(&merged, 2));
    }

    #[test]
    fn a_cross_repository_predecessor_must_reach_reviewed_pr() {
        for status in [
            TaskStatus::Admitted,
            TaskStatus::Checked,
            TaskStatus::AwaitingDecision,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ] {
            let campaign = campaign(vec![
                campaign_proposal(1, "before", 1, Some(status), Vec::new()),
                campaign_proposal(2, "after", 2, None, vec!["before"]),
            ]);
            assert!(
                !campaign_task_ready(&campaign, 2),
                "{status:?} must not release a cross-repository dependent"
            );
        }
    }

    #[test]
    fn a_dependent_waits_until_every_predecessor_settles() {
        let campaign = campaign(vec![
            campaign_proposal(1, "merged", 1, Some(TaskStatus::Merged), Vec::new()),
            campaign_proposal(2, "reviewed", 2, Some(TaskStatus::ReviewedPr), Vec::new()),
            campaign_proposal(3, "after", 1, None, vec!["merged", "reviewed"]),
        ]);
        assert!(campaign_task_ready(&campaign, 3));
    }

    #[test]
    fn campaign_readiness_is_independent_of_proposal_order() {
        let campaign = campaign(vec![
            campaign_proposal(1, "first", 1, None, Vec::new()),
            campaign_proposal(2, "second", 2, None, Vec::new()),
        ]);
        assert!(campaign_task_ready(&campaign, 1));
        assert!(
            campaign_task_ready(&campaign, 2),
            "a later ready proposal must be independently releasable"
        );
    }
}
