//! Normal GitHub delivery for one checked Candidate.
//!
//! The durable path is: ordinary non-force push, reuse or create the Task PR,
//! observe selected CI checks and trusted native reviews at the exact head,
//! publish approval evidence only after review clears, then either end at a
//! reviewed PR or perform an expected-head merge when the admitted Task already
//! carries merge authority.

use std::path::Path;

use rusqlite::Connection;

use crate::activation;
use crate::db::now_ms;
use crate::error::{Error, Result};
use crate::forge::{CheckOutcome, GitHub, PullRequest, ReviewOutcome, TrustedReview};
use crate::model::{
    DecisionSource, Delivery, DeliveryDecision, DeliveryState, ReviewDecisionRecord, ReviewVerdict,
    TaskStatus, TaskView,
};
use crate::orchestrator;
use crate::store;

pub fn branch_name(task_id: &str) -> String {
    format!("usine/{task_id}")
}

struct DeliveryContext<'a> {
    state_dir: &'a Path,
    gh: &'a GitHub,
    view: &'a TaskView,
    pull_request: &'a PullRequest,
    merge_method: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckGate {
    Passed,
    Pending,
    Failed,
    Missing,
}

fn check_gate(outcome: &CheckOutcome) -> CheckGate {
    if outcome.pending {
        CheckGate::Pending
    } else if outcome.failed {
        CheckGate::Failed
    } else if outcome.missing {
        CheckGate::Missing
    } else {
        CheckGate::Passed
    }
}

fn check_gate_error(task_id: &str, gate: CheckGate) -> Option<Error> {
    match gate {
        CheckGate::Passed => None,
        CheckGate::Pending => Some(Error::DeliveryChecksPending {
            task_id: task_id.to_owned(),
        }),
        CheckGate::Failed => Some(Error::DeliveryChecksFailed {
            task_id: task_id.to_owned(),
        }),
        CheckGate::Missing => Some(Error::DeliveryChecksMissing {
            task_id: task_id.to_owned(),
        }),
    }
}

pub fn deliver(connection: &mut Connection, state_dir: &Path, task_id: &str) -> Result<TaskView> {
    let view = task_view(connection, task_id)?;
    if view.task.status.is_terminal() {
        return Ok(view);
    }
    let Some(repository_view) = store::get_repository(connection, &view.task.repository_id)? else {
        return Err(Error::RepositoryNotFound(view.task.repository_id.clone()));
    };
    if repository_view.repository.trusted_reviewers.is_empty() {
        return Err(Error::TrustNotConfigured(view.task.repository_id.clone()));
    }
    let Some(activation) = store::latest_activation(connection, task_id)? else {
        return Err(Error::DeliveryRequiresCheckedCandidate(task_id.to_owned()));
    };
    if activation.status != crate::model::ActivationStatus::Checked {
        return Err(Error::DeliveryRequiresCheckedCandidate(task_id.to_owned()));
    }
    let Some(candidate_sha) = activation.candidate_sha.clone() else {
        return Err(Error::DeliveryRequiresCheckedCandidate(task_id.to_owned()));
    };

    let branch = branch_name(task_id);
    let merge_method = repository_view.repository.merge_method.clone();
    let gh = GitHub::new(
        &repository_view.repository.owner,
        &repository_view.repository.name,
    )?;
    if let Some(existing) = store::get_delivery(connection, task_id)? {
        if let Some(number) = existing.pr_number {
            let observed = gh.get_pull_request(number)?;
            if observed.merged {
                return finish_existing_merge(
                    connection,
                    &view,
                    existing,
                    &observed,
                    &candidate_sha,
                );
            }
        }
    }
    let repository_path = Path::new(&repository_view.repository.path);
    gh.push(repository_path, &candidate_sha, &branch)?;

    let title = pull_request_title(&view);
    let body = pull_request_body(
        &view,
        &repository_view.repository.base_branch,
        &candidate_sha,
    );
    let pull_request = gh.ensure_pull_request(
        &branch,
        &repository_view.repository.base_branch,
        &title,
        &body,
    )?;
    if !pull_request.base_ref.is_empty()
        && pull_request.base_ref != repository_view.repository.base_branch
    {
        return Err(Error::Forge {
            action: "reuse pull request",
            detail: format!(
                "pull request {} targets {} instead of {}",
                pull_request.number, pull_request.base_ref, repository_view.repository.base_branch
            ),
        });
    }

    let mut delivery = store::get_delivery(connection, task_id)?.unwrap_or_else(|| Delivery {
        task_id: task_id.to_owned(),
        candidate_sha: candidate_sha.clone(),
        branch: branch.clone(),
        pr_number: None,
        pr_url: None,
        head_sha: None,
        state: DeliveryState::Pushed,
        checks: Vec::new(),
        review_id: None,
        review_state: None,
        review_body: None,
        feedback: Vec::new(),
        decision: None,
        decision_source: None,
        merged_commit_sha: None,
        updated_at_ms: 0,
    });
    if delivery.candidate_sha != candidate_sha {
        delivery.candidate_sha = candidate_sha.clone();
        delivery.review_id = None;
        delivery.review_state = None;
        delivery.review_body = None;
        delivery.feedback = Vec::new();
        delivery.decision = None;
        delivery.decision_source = None;
        delivery.merged_commit_sha = None;
    }
    delivery.branch = branch.clone();
    delivery.pr_number = Some(pull_request.number);
    delivery.pr_url = Some(pull_request.url.clone());
    delivery.head_sha = Some(pull_request.head_sha.clone());
    delivery.state = DeliveryState::Pushed;
    delivery.updated_at_ms = now_ms()?;
    store::save_delivery(connection, &delivery)?;

    if pull_request.state != "open" || pull_request.merged {
        if pull_request.merged {
            return finish_existing_merge(
                connection,
                &view,
                delivery,
                &pull_request,
                &candidate_sha,
            );
        }
        return Err(Error::PullRequestClosed {
            number: pull_request.number,
            state: pull_request.state,
        });
    }
    if pull_request.head_sha != candidate_sha {
        return Err(Error::PullRequestHeadMismatch {
            expected: candidate_sha,
            observed: pull_request.head_sha,
        });
    }

    let checks = gh.selected_checks(
        &candidate_sha,
        &repository_view.repository.pipeline_checks,
        task_id,
    )?;
    delivery.checks = checks.checks.clone();
    delivery.updated_at_ms = now_ms()?;
    save_delivery(connection, &delivery)?;
    let gate = check_gate(&checks);
    let outcome = gh.reviews(
        pull_request.number,
        &candidate_sha,
        &repository_view.repository.trusted_reviewers,
        task_id,
    )?;
    let context = DeliveryContext {
        state_dir,
        gh: &gh,
        view: &view,
        pull_request: &pull_request,
        merge_method: &merge_method,
    };
    match outcome {
        ReviewOutcome::None => {
            if let Some(error) = check_gate_error(task_id, gate) {
                delivery.state = DeliveryState::AwaitingChecks;
                save_delivery(connection, &delivery)?;
                return Err(error);
            }
            delivery.state = DeliveryState::AwaitingReview;
            save_delivery(connection, &delivery)?;
            Err(Error::ReviewPending {
                task_id: task_id.to_owned(),
                head_sha: candidate_sha,
            })
        }
        ReviewOutcome::Approved(review) => {
            apply_review(&mut delivery, &review);
            if let Some(error) = check_gate_error(task_id, gate) {
                delivery.state = DeliveryState::AwaitingChecks;
                save_delivery(connection, &delivery)?;
                return Err(error);
            }
            save_delivery(connection, &delivery)?;
            finish_approved(connection, &context, delivery, &review, None)
        }
        ReviewOutcome::ChangesRequested(review) => {
            // A trusted request for changes is actionable regardless of the
            // selected CI result. The repaired Candidate will be checked again.
            apply_review(&mut delivery, &review);
            let record = record_review_decision(
                connection,
                task_id,
                &candidate_sha,
                &review,
                Some(DeliveryDecision::Repair),
                Some(DecisionSource::Policy),
            )?;
            apply_decision(&mut delivery, &record);
            save_delivery(connection, &delivery)?;
            repair_or_deduplicate(connection, state_dir, task_id, delivery, record)
        }
        ReviewOutcome::Commented(review) => {
            apply_review(&mut delivery, &review);
            let record =
                record_review_decision(connection, task_id, &candidate_sha, &review, None, None)?;
            apply_decision(&mut delivery, &record);
            if record.decision == Some(DeliveryDecision::Merge) && gate != CheckGate::Passed {
                delivery.state = DeliveryState::AwaitingChecks;
            }
            save_delivery(connection, &delivery)?;
            if record.decision.is_some() {
                return finish_decided(connection, &context, delivery, record);
            }

            // Persist the bounded request and check results before waking. A
            // failed launch must not consume the decision opportunity.
            delivery.state = DeliveryState::AwaitingDecision;
            delivery.updated_at_ms = now_ms()?;
            save_delivery(connection, &delivery)?;
            if orchestrator::configured() {
                orchestrator::wake(
                    connection,
                    state_dir,
                    task_id,
                    &delivery,
                    &record,
                    view.task.merge_authorized,
                )?;
                if let Some(refreshed) =
                    store::get_review_decision(connection, task_id, &candidate_sha, review.id)?
                {
                    if refreshed.decision.is_some() {
                        apply_decision(&mut delivery, &refreshed);
                        save_delivery(connection, &delivery)?;
                        return finish_decided(connection, &context, delivery, refreshed);
                    }
                }
            }
            Err(Error::DecisionPending {
                task_id: task_id.to_owned(),
                candidate_sha,
                review_id: review.id,
            })
        }
    }
}

pub fn decide(
    connection: &mut Connection,
    task_id: &str,
    candidate_sha: &str,
    review_id: i64,
    decision: &str,
) -> Result<TaskView> {
    let decision = DeliveryDecision::parse(decision).ok_or_else(|| {
        Error::InvalidReviewDecision(
            "decision must be 'repair' or 'merge' for the reviewed head".to_owned(),
        )
    })?;
    let view = task_view(connection, task_id)?;
    let Some(record) = store::get_review_decision(connection, task_id, candidate_sha, review_id)?
    else {
        return Err(Error::ReviewDecisionNotFound {
            task_id: task_id.to_owned(),
            candidate_sha: candidate_sha.to_owned(),
            review_id,
        });
    };
    if record.review_state != ReviewVerdict::Commented {
        return Err(Error::ReviewDecisionNotRequired {
            task_id: task_id.to_owned(),
            candidate_sha: candidate_sha.to_owned(),
            review_id,
        });
    }
    if let Some(existing) = record.decision {
        if existing == decision {
            return Ok(view);
        }
        return Err(Error::ReviewDecisionConflict {
            task_id: task_id.to_owned(),
            candidate_sha: candidate_sha.to_owned(),
            review_id,
            existing: existing.as_str(),
        });
    }
    let updated = store::set_review_decision(
        connection,
        task_id,
        candidate_sha,
        review_id,
        decision,
        DecisionSource::Operator,
    )?;
    if let Some(mut delivery) = store::get_delivery(connection, task_id)? {
        if delivery.candidate_sha == candidate_sha {
            apply_decision(&mut delivery, &updated);
            delivery.updated_at_ms = now_ms()?;
            save_delivery(connection, &delivery)?;
        }
    }
    task_view(connection, task_id)
}

fn finish_decided(
    connection: &mut Connection,
    context: &DeliveryContext<'_>,
    delivery: Delivery,
    record: ReviewDecisionRecord,
) -> Result<TaskView> {
    match record.decision {
        Some(DeliveryDecision::Repair) => repair_or_deduplicate(
            connection,
            context.state_dir,
            &context.view.task.id,
            delivery,
            record,
        ),
        Some(DeliveryDecision::Merge) => {
            let review = TrustedReview {
                id: record.review_id,
                state: record.review_state,
                body: record.body.clone(),
                feedback: record.feedback.clone(),
            };
            finish_approved(
                connection,
                context,
                delivery,
                &review,
                record.decision_source,
            )
        }
        None => Err(Error::DecisionPending {
            task_id: context.view.task.id.clone(),
            candidate_sha: delivery.candidate_sha,
            review_id: record.review_id,
        }),
    }
}

fn finish_approved(
    connection: &mut Connection,
    context: &DeliveryContext<'_>,
    mut delivery: Delivery,
    review: &TrustedReview,
    decision_source: Option<DecisionSource>,
) -> Result<TaskView> {
    let checks_passed = delivery.checks.iter().all(|check| check.state == "success");
    if !checks_passed {
        return Err(Error::DeliveryChecksFailed {
            task_id: context.view.task.id.clone(),
        });
    }
    let marker = approval_marker(&context.view.task.id, &delivery.candidate_sha, review.id);
    let body = approval_body(context.view, &delivery, review, decision_source);
    context
        .gh
        .publish_approval(context.pull_request.number, &marker, &body)?;
    delivery.state = DeliveryState::Approved;
    delivery.updated_at_ms = now_ms()?;
    save_delivery(connection, &delivery)?;

    if !context.view.task.merge_authorized {
        return finish_terminal(connection, delivery, TaskStatus::ReviewedPr);
    }

    let fresh = context.gh.get_pull_request(context.pull_request.number)?;
    if fresh.merged {
        let candidate_sha = delivery.candidate_sha.clone();
        return finish_existing_merge(connection, context.view, delivery, &fresh, &candidate_sha);
    }
    if fresh.state != "open" {
        return Err(Error::PullRequestClosed {
            number: fresh.number,
            state: fresh.state,
        });
    }
    if fresh.head_sha != delivery.candidate_sha {
        return Err(Error::PullRequestHeadMismatch {
            expected: delivery.candidate_sha.clone(),
            observed: fresh.head_sha,
        });
    }
    let merge_sha = context.gh.merge(
        context.pull_request.number,
        &delivery.candidate_sha,
        context.merge_method,
    )?;
    delivery.state = DeliveryState::Merged;
    delivery.merged_commit_sha = Some(merge_sha);
    delivery.updated_at_ms = now_ms()?;
    finish_terminal(connection, delivery, TaskStatus::Merged)
}

fn finish_existing_merge(
    connection: &mut Connection,
    view: &TaskView,
    mut delivery: Delivery,
    pull_request: &PullRequest,
    current_candidate: &str,
) -> Result<TaskView> {
    if delivery.candidate_sha != current_candidate {
        return Err(Error::MergedPullRequestMismatch {
            detail: format!(
                "persisted Candidate {} is not the current checked Candidate {current_candidate}",
                delivery.candidate_sha
            ),
        });
    }
    if pull_request.head_sha != current_candidate {
        return Err(Error::MergedPullRequestMismatch {
            detail: format!(
                "merged pull request head {} is not the persisted Candidate {current_candidate}",
                pull_request.head_sha
            ),
        });
    }
    if delivery.head_sha.as_deref() != Some(pull_request.head_sha.as_str()) {
        return Err(Error::MergedPullRequestMismatch {
            detail: format!(
                "persisted delivery head {} does not match merged pull request head {}",
                delivery.head_sha.as_deref().unwrap_or("-"),
                pull_request.head_sha
            ),
        });
    }
    if delivery.pr_number != Some(pull_request.number) {
        return Err(Error::MergedPullRequestMismatch {
            detail: format!(
                "persisted pull request {:?} does not match merged pull request {}",
                delivery.pr_number, pull_request.number
            ),
        });
    }
    if !matches!(
        delivery.state,
        DeliveryState::Approved | DeliveryState::ReviewedPr | DeliveryState::Merged
    ) {
        return Err(Error::MergedPullRequestMismatch {
            detail: format!(
                "persisted delivery state {} does not record review clearance",
                delivery.state.as_str()
            ),
        });
    }
    let cleared = delivery.review_id.is_some()
        && (delivery.review_state == Some(ReviewVerdict::Approved)
            || (delivery.review_state == Some(ReviewVerdict::Commented)
                && delivery.decision == Some(DeliveryDecision::Merge)));
    if !cleared {
        return Err(Error::MergedPullRequestMismatch {
            detail: "no persisted trusted review cleared this exact Candidate".to_owned(),
        });
    }
    if !delivery.checks.iter().all(|check| check.state == "success") {
        return Err(Error::MergedPullRequestMismatch {
            detail: "selected checks were not all successful before the merge was observed"
                .to_owned(),
        });
    }
    let Some(merge_sha) = pull_request.merge_commit_sha.clone() else {
        return Err(Error::MergeRefused {
            detail: "pull request is merged without an exact merge commit SHA".to_owned(),
        });
    };
    if !crate::model::is_exact_sha(&merge_sha) {
        return Err(Error::MergeRefused {
            detail: format!("merge commit {merge_sha} is not an exact SHA"),
        });
    }
    delivery.merged_commit_sha = Some(merge_sha);
    if view.task.merge_authorized {
        delivery.state = DeliveryState::Merged;
        finish_terminal(connection, delivery, TaskStatus::Merged)
    } else {
        delivery.state = DeliveryState::ReviewedPr;
        finish_terminal(connection, delivery, TaskStatus::ReviewedPr)
    }
}

fn finish_terminal(
    connection: &mut Connection,
    mut delivery: Delivery,
    status: TaskStatus,
) -> Result<TaskView> {
    delivery.state = if status == TaskStatus::Merged {
        DeliveryState::Merged
    } else {
        DeliveryState::ReviewedPr
    };
    delivery.updated_at_ms = now_ms()?;
    store::complete_delivery(connection, &delivery, status)?;
    task_view(connection, &delivery.task_id)
}

fn repair_or_deduplicate(
    connection: &mut Connection,
    state_dir: &Path,
    task_id: &str,
    delivery: Delivery,
    record: ReviewDecisionRecord,
) -> Result<TaskView> {
    if record.repair_activation.is_some() {
        return task_view(connection, task_id);
    }
    let result = activation::activate_repair(
        connection,
        state_dir,
        task_id,
        &delivery.candidate_sha,
        record.review_id,
        &record.body,
        &record.feedback,
    )?;
    if let Some(activation) = result.activation.as_ref() {
        let _ = store::set_repair_activation(
            connection,
            task_id,
            &delivery.candidate_sha,
            record.review_id,
            activation.number,
        )?;
    }
    Ok(result)
}

fn record_review_decision(
    connection: &Connection,
    task_id: &str,
    candidate_sha: &str,
    review: &TrustedReview,
    decision: Option<DeliveryDecision>,
    source: Option<DecisionSource>,
) -> Result<ReviewDecisionRecord> {
    if let Some(existing) =
        store::get_review_decision(connection, task_id, candidate_sha, review.id)?
    {
        if existing.decision.is_none() {
            if let Some(decision) = decision {
                return store::set_review_decision(
                    connection,
                    task_id,
                    candidate_sha,
                    review.id,
                    decision,
                    source.unwrap_or(DecisionSource::Policy),
                );
            }
        }
        return Ok(existing);
    }
    let now = now_ms()?;
    let record = ReviewDecisionRecord {
        task_id: task_id.to_owned(),
        candidate_sha: candidate_sha.to_owned(),
        review_id: review.id,
        review_state: review.state,
        body: review.body.clone(),
        feedback: review.feedback.clone(),
        decision,
        decision_source: source,
        wake_started_at_ms: None,
        repair_activation: None,
        created_at_ms: now,
        updated_at_ms: now,
    };
    store::insert_review_decision(connection, &record)
}

fn apply_review(delivery: &mut Delivery, review: &TrustedReview) {
    delivery.review_id = Some(review.id);
    delivery.review_state = Some(review.state);
    delivery.review_body = Some(review.body.clone());
    delivery.feedback = review.feedback.clone();
}

fn apply_decision(delivery: &mut Delivery, record: &ReviewDecisionRecord) {
    delivery.decision = record.decision;
    delivery.decision_source = record.decision_source;
}

fn save_delivery(connection: &Connection, delivery: &Delivery) -> Result<()> {
    store::save_delivery(connection, delivery)
}

fn approval_marker(task_id: &str, candidate_sha: &str, review_id: i64) -> String {
    format!("<!-- usine:approval task={task_id} sha={candidate_sha} review={review_id} -->")
}

fn approval_body(
    view: &TaskView,
    delivery: &Delivery,
    review: &TrustedReview,
    decision_source: Option<DecisionSource>,
) -> String {
    let mut body = String::new();
    body.push_str(&approval_marker(
        &view.task.id,
        &delivery.candidate_sha,
        review.id,
    ));
    body.push_str("\nUsine approval evidence\n\n");
    body.push_str(&format!("Task: `{}`\n", view.task.id));
    body.push_str(&format!("Candidate: `{}`\n", delivery.candidate_sha));
    body.push_str(&format!(
        "Trusted review: `{}` ({})\n",
        review.id,
        review.state.as_str()
    ));
    if let Some(source) = decision_source {
        body.push_str(&format!(
            "Review decision: `{}` ({})\n",
            delivery.decision.map_or("none", DeliveryDecision::as_str),
            source.as_str()
        ));
    }
    body.push_str("Selected checks:\n");
    if delivery.checks.is_empty() {
        body.push_str("- none selected\n");
    } else {
        for check in &delivery.checks {
            body.push_str(&format!("- `{}`: {}\n", check.name, check.state));
        }
    }
    body.push_str(&format!(
        "Merge authority from the admitted Task contract: {}\n",
        if view.task.merge_authorized {
            "yes"
        } else {
            "no"
        }
    ));
    body
}

fn pull_request_title(view: &TaskView) -> String {
    format!("Task {}", view.task.id)
}

fn pull_request_body(view: &TaskView, base_branch: &str, candidate_sha: &str) -> String {
    let mut body = String::new();
    body.push_str(&format!("Task: `{}`\n", view.task.id));
    body.push_str(&format!("Base branch: `{base_branch}`\n"));
    body.push_str(&format!("Task base SHA: `{}`\n", view.task.base_sha));
    body.push_str(&format!("Candidate SHA: `{candidate_sha}`\n\n"));
    body.push_str("Acceptance:\n");
    for item in &view.task.acceptance {
        body.push_str(&format!("- {}\n", item.trim()));
    }
    if !view.task.non_goals.is_empty() {
        body.push_str("\nNon-goals:\n");
        for item in &view.task.non_goals {
            body.push_str(&format!("- {}\n", item.trim()));
        }
    }
    body.push_str("\nHost checks:\n");
    if view.checks.is_empty() {
        body.push_str("- none recorded\n");
    } else {
        for check in &view.checks {
            body.push_str(&format!("- `{}`: {}\n", check.name, check.status.as_str()));
        }
    }
    body.push_str(
        "\nUsine publishes approval evidence only after a trusted native review clears this exact head.\n",
    );
    body
}

fn task_view(connection: &Connection, task_id: &str) -> Result<TaskView> {
    store::get_task(connection, task_id)?.ok_or_else(|| Error::TaskNotFound(task_id.to_owned()))
}
