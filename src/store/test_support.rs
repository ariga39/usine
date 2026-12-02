//! Shared fixtures for the store's domain test modules.

#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rusqlite::Connection;

use super::*;

pub(crate) const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
pub(crate) const CANDIDATE: &str = "2222222222222222222222222222222222222222";
pub(crate) const REPAIRED: &str = "4444444444444444444444444444444444444444";
pub(crate) const STALE: &str = "3333333333333333333333333333333333333333";

pub(crate) fn checked_task(connection: &mut rusqlite::Connection) -> i64 {
    let repository =
        register_repository(connection, "/tmp/usine-repair-repository").expect("repository");
    set_delivery_settings(
        connection,
        repository.id,
        &DeliverySettings {
            owner: "owner".to_owned(),
            name: "repository".to_owned(),
            base_branch: "main".to_owned(),
            trusted_reviewers: vec!["compte-rendu".to_owned()],
            checks: vec!["compte-rendu".to_owned()],
            wake_command: None,
            merge_method: Default::default(),
        },
    )
    .expect("delivery settings");
    let task = admit_task(
        connection,
        repository.id,
        SHA,
        vec!["keep the original behavior".to_owned()],
        TaskAuthorization { merge: false },
    )
    .expect("task");
    let settings = get_delivery_settings(connection, repository.id)
        .expect("delivery settings")
        .expect("bound delivery");
    let delivery = serde_json::to_string(&settings).expect("delivery json");
    connection
        .execute(
            "UPDATE tasks SET status = 'checked', candidate_sha = ?1, published_sha = ?1, \
                 branch = 'usine/test/task-1', delivery_pending = 1, delivery = ?2 WHERE id = ?3",
            rusqlite::params![CANDIDATE, delivery, task.id],
        )
        .expect("checked task");
    task.id
}

pub(crate) fn repair_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
    let task_id = checked_task(connection);
    let repository_id = connection
        .query_row(
            "SELECT repository_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get::<_, i64>(0),
        )
        .expect("repository id");
    record_pull_request(
        connection,
        task_id,
        &PullRequestFact {
            number: 12,
            url: "https://example.invalid/pull/12".to_owned(),
            state: "open".to_owned(),
            head_sha: CANDIDATE.to_owned(),
            head_ref: "usine/test/task-1".to_owned(),
            base_branch: "main".to_owned(),
            merged: false,
            merge_commit_sha: None,

            base_sha: String::new(),
            mergeable_state: None,
        },
    )
    .expect("pull request");
    upsert_review(
        connection,
        task_id,
        &ReviewFact {
            review_id: 5,
            sha: CANDIDATE.to_owned(),
            state: "CHANGES_REQUESTED".to_owned(),
            author: "compte-rendu".to_owned(),
            body: "fix".to_owned(),
            submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
        },
    )
    .expect("triggering review");
    (task_id, repository_id)
}

pub(crate) fn feedback() -> RepairFeedback {
    RepairFeedback {
        review_id: 5,
        reviewed_sha: CANDIDATE.to_owned(),
        author: "compte-rendu".to_owned(),
        body: "fix".to_owned(),
        comments: Vec::new(),
    }
}

pub(crate) fn repair_job_count(connection: &rusqlite::Connection, task_id: i64) -> usize {
    list_code_jobs(connection, Some(task_id))
        .expect("code jobs")
        .into_iter()
        .filter(|job| job.repair_review_id.is_some())
        .count()
}

pub(crate) fn comment(
    connection: &mut rusqlite::Connection,
    task_id: i64,
    comment_id: i64,
    review_id: i64,
    sha: &str,
    body: &str,
) {
    comment_by(
        connection,
        task_id,
        comment_id,
        review_id,
        sha,
        "compte-rendu",
        body,
    );
}

pub(crate) fn comment_by(
    connection: &mut rusqlite::Connection,
    task_id: i64,
    comment_id: i64,
    review_id: i64,
    sha: &str,
    author: &str,
    body: &str,
) {
    connection
        .execute(
            "INSERT INTO github_review_comments \
                     (task_id, comment_id, review_id, sha, author, path, line, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'src/lib.rs', 7, ?6)",
            rusqlite::params![task_id, comment_id, review_id, sha, author, body],
        )
        .expect("comment");
}

pub(crate) fn commented_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
    let (task_id, repository_id) = delivery_ready(connection);
    upsert_review(
        connection,
        task_id,
        &ReviewFact {
            review_id: 5,
            sha: CANDIDATE.to_owned(),
            state: "COMMENTED".to_owned(),
            author: "compte-rendu".to_owned(),
            body: "consider the boundary".to_owned(),
            submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
        },
    )
    .expect("commented review");
    (task_id, repository_id)
}

pub(crate) fn check_failure_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
    let (task_id, repository_id) = delivery_ready(connection);
    replace_observations(
        connection,
        task_id,
        CANDIDATE,
        &[],
        &[],
        &[CheckFact {
            sha: CANDIDATE.to_owned(),
            name: "compte-rendu".to_owned(),
            run_id: 10,
            check_suite_id: 100,
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
        }],
    )
    .expect("failed checks");
    (task_id, repository_id)
}

fn delivery_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
    let task_id = checked_task(connection);
    let repository_id = connection
        .query_row(
            "SELECT repository_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get::<_, i64>(0),
        )
        .expect("repository id");
    record_pull_request(
        connection,
        task_id,
        &PullRequestFact {
            number: 12,
            url: "https://example.invalid/pull/12".to_owned(),
            state: "open".to_owned(),
            head_sha: CANDIDATE.to_owned(),
            head_ref: "usine/test/task-1".to_owned(),
            base_branch: "main".to_owned(),
            merged: false,
            merge_commit_sha: None,

            base_sha: String::new(),
            mergeable_state: None,
        },
    )
    .expect("pull request");
    (task_id, repository_id)
}

pub(crate) fn adoption_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
    let task_id = checked_task(connection);
    let repository_id = connection
        .query_row(
            "SELECT repository_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get::<_, i64>(0),
        )
        .expect("repository id");
    record_pull_request(
        connection,
        task_id,
        &PullRequestFact {
            number: 12,
            url: "https://example.invalid/pull/12".to_owned(),
            state: "open".to_owned(),
            head_sha: STALE.to_owned(),
            head_ref: "usine/test/task-1".to_owned(),
            base_branch: "main".to_owned(),
            merged: false,
            merge_commit_sha: None,
            base_sha: String::new(),
            mergeable_state: None,
        },
    )
    .expect("pull request");
    (task_id, repository_id)
}

pub(crate) fn local_check_evidence(connection: &rusqlite::Connection, task_id: i64) {
    let repository_id: i64 = connection
        .query_row(
            "SELECT repository_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .expect("repository id");
    let checks = serde_json::to_string(&vec![CheckEvidence {
        id: "acceptance".to_owned(),
        kind: CheckKind::Acceptance,
        command: "true".to_owned(),
        status: CheckStatus::Passed,
        exit_code: Some(0),
        output: "passed".to_owned(),
    }])
    .expect("checks json");
    connection
        .execute(
            "INSERT INTO code_jobs \
                     (repository_id, task_id, status, source_sha, candidate_sha, \
                      implementer_vm, verifier_vm, checks, created_at_ms) \
                 VALUES (?1, ?2, 'succeeded', ?3, ?4, 'implementer', 'verifier', ?5, 1)",
            rusqlite::params![repository_id, task_id, SHA, CANDIDATE, checks],
        )
        .expect("code job evidence");
}

pub(crate) fn failed_project_check() -> CheckEvidence {
    CheckEvidence {
        id: "project".to_owned(),
        kind: CheckKind::Project,
        command: "false".to_owned(),
        status: CheckStatus::Failed,
        exit_code: Some(1),
        output: "project check failed".to_owned(),
    }
}

pub(crate) fn fail_manual_follow_up(connection: &mut Connection, task_id: i64) -> CodeJob {
    let follow_up = start_manual_code_job(
        connection,
        task_id,
        CANDIDATE,
        &ManualRun::Feedback {
            feedback: "follow up on the candidate".to_owned(),
        },
        None,
        "test",
    )
    .expect("manual follow-up");
    record_code_job_candidate(connection, follow_up.id, REPAIRED).expect("freeze follow-up");
    finish_code_job(
        connection,
        follow_up.id,
        CodeJobStatus::Failed,
        Some(REPAIRED),
        &[failed_project_check()],
        Some("verification failed"),
        false,
    )
    .expect("failed follow-up")
}

pub(crate) fn wake(connection: &mut rusqlite::Connection, task_id: i64, repository_id: i64) {
    let job = start_notify_job(connection, repository_id, task_id, CANDIDATE, 5)
        .expect("notify")
        .expect("notify started");
    finish_notify_job(connection, job.id, CodeJobStatus::Succeeded, None).expect("notify finished");
}

pub(crate) fn proposal(key: &str, repository_id: i64, dependencies: Vec<&str>) -> NewCampaignTask {
    NewCampaignTask {
        key: key.to_owned(),
        repository_id,
        base_sha: SHA.to_owned(),
        title: None,
        instructions: None,
        acceptance: vec![format!("{key} is accepted")],
        acceptance_checks: Vec::new(),
        authorization: TaskAuthorization { merge: false },
        dependencies: dependencies.into_iter().map(str::to_owned).collect(),
        resolves: None,
    }
}

pub(crate) fn campaign_plan(repository_id: i64, proposals: Vec<NewCampaignTask>) -> NewCampaign {
    NewCampaign {
        repository_id,
        anchor_sha: SHA.to_owned(),
        goal: "deliver the campaign goal".to_owned(),
        proposals,
    }
}

pub(crate) fn settled_local_campaign(
    connection: &mut Connection,
    name: &str,
) -> (Repository, Campaign, Task) {
    let repository = register_repository(connection, name).expect("repo");
    let campaign = publish_campaign(
        connection,
        &campaign_plan(
            repository.id,
            vec![proposal("root", repository.id, Vec::new())],
        ),
    )
    .expect("campaign");
    let task = release_campaign_task(connection, campaign.proposals[0].id)
        .expect("release")
        .expect("released");
    let job =
        start_code_job(connection, repository.id, task.id, SHA, "namespace").expect("code job");
    finish_code_job(
        connection,
        job.id,
        CodeJobStatus::Succeeded,
        Some(CANDIDATE),
        &[],
        None,
        false,
    )
    .expect("finish code job");
    let campaign = get_campaign(connection, campaign.id).expect("campaign");
    let task = get_task(connection, task.id).expect("settled task");
    (repository, campaign, task)
}
