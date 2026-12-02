//! Immutable Campaign Goals, proposal release, assessment, and abandonment facts.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::*;

/// One Task proposal in an immutable Campaign Goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCampaignTask {
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    pub title: Option<String>,
    pub instructions: Option<String>,
    pub acceptance: Vec<String>,
    pub acceptance_checks: Vec<AcceptanceCheck>,
    pub authorization: TaskAuthorization,
    pub dependencies: Vec<String>,
    /// Original proposal key whose failed gap this corrective Task resolves.
    pub resolves: Option<String>,
}

/// A Goal publication request before any durable fact is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCampaign {
    pub repository_id: i64,
    pub anchor_sha: String,
    pub goal: String,
    pub proposals: Vec<NewCampaignTask>,
}

/// Lifecycle of one immutable Campaign Goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignStatus {
    Published,
    Accepted,
    Abandoned,
}

impl CampaignStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Published => PUBLISHED,
            Self::Accepted => ACCEPTED,
            Self::Abandoned => ABANDONED,
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            PUBLISHED => Ok(Self::Published),
            ACCEPTED => Ok(Self::Accepted),
            ABANDONED => Ok(Self::Abandoned),
            other => Err(Error::internal(format!(
                "unsupported campaign status {other} in the database"
            ))),
        }
    }
}

/// The responsible orchestrator's bounded verdict for one evidence frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignVerdict {
    Satisfied,
    Gaps,
    Inconclusive,
}

impl CampaignVerdict {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Satisfied => SATISFIED,
            Self::Gaps => GAPS,
            Self::Inconclusive => INCONCLUSIVE,
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            SATISFIED => Ok(Self::Satisfied),
            GAPS => Ok(Self::Gaps),
            INCONCLUSIVE => Ok(Self::Inconclusive),
            other => Err(Error::internal(format!(
                "unsupported campaign verdict {other} in the database"
            ))),
        }
    }
}

/// Exact-SHA delivery evidence recorded on one released proposal Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignDeliveryEvidence {
    pub branch: Option<String>,
    pub published_sha: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub pr_state: Option<String>,
    pub pr_head_sha: Option<String>,
    pub pr_head_ref: Option<String>,
    pub pr_base_branch: Option<String>,
    pub pr_merged: bool,
}

/// One immutable Task proposal with its released Task and delivery evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignTask {
    pub id: i64,
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    pub title: Option<String>,
    pub instructions: Option<String>,
    pub acceptance: Vec<String>,
    pub acceptance_checks: Vec<AcceptanceCheck>,
    pub authorization: TaskAuthorization,
    pub dependencies: Vec<String>,
    pub corrective: bool,
    pub resolves: Option<String>,
    pub assessment_trigger: Option<String>,
    pub task_id: Option<i64>,
    pub task_status: Option<TaskStatus>,
    pub task_candidate_sha: Option<String>,
    pub task_failure: Option<String>,
    pub delivery_configured: bool,
    pub delivery_base_branch: Option<String>,
    pub required_checks: Vec<String>,
    pub delivery: Option<CampaignDeliveryEvidence>,
    /// Local verification of the candidate, or the latest attempt's diagnostics before verification.
    pub checks: Vec<CheckEvidence>,
    pub head_checks: Vec<NotifyHeadCheck>,
}

/// One recorded assessment of an exact Campaign evidence frontier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CampaignAssessment {
    pub trigger: String,
    pub evidence_hash: String,
    pub verdict: CampaignVerdict,
    pub summary: String,
    pub accepted: bool,
    pub created_at_ms: i64,
}

/// One deduplicated Campaign assessment wakeup attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CampaignNotifyAttempt {
    pub trigger: String,
    pub evidence_hash: String,
    pub status: CodeJobStatus,
}

/// One published Campaign Goal and its Task proposals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Campaign {
    pub id: i64,
    pub repository_id: i64,
    pub anchor_sha: String,
    pub goal: String,
    pub status: CampaignStatus,
    pub created_at_ms: i64,
    pub checkpoints: Vec<i64>,
    pub assessment: Option<CampaignAssessment>,
    pub notifications: Vec<CampaignNotifyAttempt>,
    pub proposals: Vec<CampaignTask>,
}

/// One bounded evidence item delivered to the responsible orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignNotifyPayload {
    pub campaign_id: i64,
    pub goal: String,
    pub trigger: String,
    pub evidence_hash: String,
    pub anchor_sha: String,
    pub proposals: Vec<CampaignTask>,
}

/// One single-shot, deduplicated Campaign assessment wakeup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CampaignNotifyJob {
    pub id: i64,
    pub campaign_id: i64,
    pub trigger: String,
    pub evidence_hash: String,
    pub status: CodeJobStatus,
    pub payload: CampaignNotifyPayload,
    pub failure: Option<String>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Host facts needed to release one ready Task proposal.
///
/// The proposal's `base_sha` remains the immutable publication base. When a
/// dependent follows same-repository predecessors, `same_repository_integrations`
/// names the exact merged commits its admitted Task base must contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CampaignRelease {
    pub campaign_task_id: i64,
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    pub title: Option<String>,
    pub instructions: Option<String>,
    pub acceptance: Vec<String>,
    pub acceptance_checks: Vec<AcceptanceCheck>,
    pub authorization: TaskAuthorization,
    pub delivery: Option<DeliverySettings>,
    pub same_repository_integrations: Vec<String>,
}

/// Validate one Campaign Goal and its proposal DAG before publication.
pub(crate) fn validate_new_campaign(campaign: &NewCampaign) -> Result<()> {
    validate_exact_sha("anchor_sha", &campaign.anchor_sha)?;
    validate_text("goal", &campaign.goal)?;
    let mut proposals_by_key = std::collections::HashMap::new();
    for proposal in &campaign.proposals {
        validate_text("proposal key", &proposal.key)?;
        validate_exact_sha("base_sha", &proposal.base_sha)?;
        if let Some(title) = &proposal.title {
            validate_text("title", title)?;
        }
        if let Some(instructions) = &proposal.instructions {
            validate_text("instructions", instructions)?;
        }
        normalize_acceptance(proposal.acceptance.clone())?;
        normalize_acceptance_checks(proposal.acceptance_checks.clone())?;
        if proposal.resolves.is_some() {
            return Err(Error::invalid(format!(
                "initial proposal {} cannot resolve an earlier gap",
                proposal.key
            )));
        }
        if proposals_by_key
            .insert(proposal.key.as_str(), proposal)
            .is_some()
        {
            return Err(Error::invalid(format!(
                "proposal key {} is duplicated",
                proposal.key
            )));
        }
    }
    for proposal in &campaign.proposals {
        let mut seen = std::collections::HashSet::new();
        for dependency in &proposal.dependencies {
            validate_text("dependency", dependency)?;
            if !seen.insert(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} lists dependency {} more than once",
                    proposal.key, dependency
                )));
            }
            if dependency == &proposal.key {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on itself",
                    proposal.key
                )));
            }
            if !proposals_by_key.contains_key(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} depends on unknown proposal {}",
                    proposal.key, dependency
                )));
            }
        }
    }
    let mut visiting = std::collections::HashSet::new();
    let mut visited = std::collections::HashSet::new();
    for proposal in &campaign.proposals {
        visit_campaign_proposal(
            &proposal.key,
            &proposals_by_key,
            &mut visiting,
            &mut visited,
        )?;
    }
    Ok(())
}

fn visit_campaign_proposal<'a>(
    key: &'a str,
    proposals: &std::collections::HashMap<&'a str, &'a NewCampaignTask>,
    visiting: &mut std::collections::HashSet<&'a str>,
    visited: &mut std::collections::HashSet<&'a str>,
) -> Result<()> {
    if visited.contains(key) {
        return Ok(());
    }
    if !visiting.insert(key) {
        return Err(Error::invalid(format!(
            "campaign dependency cycle includes proposal {key}"
        )));
    }
    let proposal = proposals.get(key).ok_or_else(|| {
        Error::internal(format!(
            "proposal {key} disappeared during campaign validation"
        ))
    })?;
    for dependency in &proposal.dependencies {
        visit_campaign_proposal(dependency, proposals, visiting, visited)?;
    }
    visiting.remove(key);
    visited.insert(key);
    Ok(())
}

/// Publish one immutable Campaign Goal and its Task proposals.
pub fn publish_campaign(connection: &mut Connection, campaign: &NewCampaign) -> Result<Campaign> {
    validate_new_campaign(campaign)?;
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, campaign.repository_id)?;
    for proposal in &campaign.proposals {
        get_repository(&transaction, proposal.repository_id)?;
    }
    transaction.execute(
        "INSERT INTO campaigns (repository_id, anchor_sha, goal, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            campaign.repository_id,
            campaign.anchor_sha,
            campaign.goal,
            created_at_ms
        ],
    )?;
    let campaign_id = transaction.last_insert_rowid();
    for proposal in &campaign.proposals {
        let acceptance =
            serde_json::to_string(&normalize_acceptance(proposal.acceptance.clone())?)?;
        let acceptance_checks = serde_json::to_string(&normalize_acceptance_checks(
            proposal.acceptance_checks.clone(),
        )?)?;
        let dependencies = serde_json::to_string(&proposal.dependencies)?;
        transaction.execute(
            "INSERT INTO campaign_tasks \
                 (campaign_id, proposal_key, repository_id, base_sha, title, instructions, \
                  acceptance, acceptance_checks, merge_authorized, dependencies) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                campaign_id,
                proposal.key,
                proposal.repository_id,
                proposal.base_sha,
                proposal.title,
                proposal.instructions,
                acceptance,
                acceptance_checks,
                i64::from(proposal.authorization.merge),
                dependencies
            ],
        )?;
    }
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

/// Load one published Campaign and the current state of its proposals.
pub fn get_campaign(connection: &Connection, id: i64) -> Result<Campaign> {
    load_campaign(connection, id)
}

fn load_campaign(connection: &Connection, id: i64) -> Result<Campaign> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, anchor_sha, goal, status, created_at_ms \
             FROM campaigns WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("campaign {id} does not exist")))?;
    let mut statement = connection.prepare(
        "SELECT ct.id, ct.proposal_key, ct.repository_id, ct.base_sha, ct.title, \
                ct.instructions, ct.acceptance_checks, ct.acceptance, ct.merge_authorized, \
                ct.dependencies, ct.corrective, ct.resolves, ct.assessment_trigger, ct.task_id, \
                t.status, t.candidate_sha, t.failure, t.branch, t.published_sha, t.delivery \
         FROM campaign_tasks ct LEFT JOIN tasks t ON t.id = ct.task_id \
         WHERE ct.campaign_id = ?1 ORDER BY ct.id",
    )?;
    let rows = statement
        .query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, bool>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<i64>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?,
                row.get::<_, Option<String>>(19)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut proposals = Vec::with_capacity(rows.len());
    for (
        proposal_id,
        key,
        repository_id,
        base_sha,
        title,
        instructions,
        acceptance_checks,
        acceptance,
        merge_authorized,
        dependencies,
        corrective,
        resolves,
        assessment_trigger,
        task_id,
        task_status,
        task_candidate_sha,
        task_failure,
        task_branch,
        task_published_sha,
        task_delivery,
    ) in rows
    {
        let task_status = task_status.as_deref().map(TaskStatus::parse).transpose()?;
        // Requirements are bound to the Task when its CodeJob finishes. A
        // later repository-delivery change never rewrites an existing Task.
        let delivery_settings = match task_delivery {
            Some(delivery) => Some(serde_json::from_str::<DeliverySettings>(&delivery)?),
            None => None,
        };
        let delivery_configured = delivery_settings.is_some();
        let required_checks = delivery_settings
            .as_ref()
            .map(|settings| settings.checks.clone())
            .unwrap_or_default();
        let delivery_base_branch = delivery_settings
            .as_ref()
            .map(|settings| settings.base_branch.clone());
        let mut delivery = None;
        let mut checks = Vec::new();
        let mut head_checks = Vec::new();
        if let Some(task_id) = task_id {
            if let Some(pr) = connection
                .query_row(
                    "SELECT number, url, state, head_sha, head_ref, base_branch, merged \
                     FROM pull_requests WHERE task_id = ?1",
                    [task_id],
                    |row| {
                        Ok(CampaignDeliveryEvidence {
                            branch: None,
                            published_sha: None,
                            pr_number: Some(row.get(0)?),
                            pr_url: Some(row.get(1)?),
                            pr_state: Some(row.get(2)?),
                            pr_head_sha: Some(row.get(3)?),
                            pr_head_ref: Some(row.get(4)?),
                            pr_base_branch: Some(row.get(5)?),
                            pr_merged: row.get(6)?,
                        })
                    },
                )
                .optional()?
            {
                delivery = Some(pr);
            }
            let claims_verified_candidate = task_candidate_sha.is_some()
                && matches!(
                    task_status,
                    Some(
                        TaskStatus::Checked
                            | TaskStatus::AwaitingDecision
                            | TaskStatus::ReviewedPr
                            | TaskStatus::Merged
                    )
                );
            let job = match verified_code_job(connection, task_id, task_candidate_sha.as_deref())? {
                None if !claims_verified_candidate => {
                    latest_code_job_for_task(connection, task_id)?
                }
                verified => verified,
            };
            if let Some(job) = job {
                checks = job.checks;
            }
            let mut statement = connection.prepare(
                "SELECT name, run_id, check_suite_id, status, conclusion FROM github_check_runs \
                 WHERE task_id = ?1 AND sha = COALESCE(?2, sha) ORDER BY name, run_id",
            )?;
            head_checks = statement
                .query_map(params![task_id, task_candidate_sha], |row| {
                    Ok(NotifyHeadCheck {
                        name: row.get(0)?,
                        run_id: row.get(1)?,
                        check_suite_id: row.get(2)?,
                        status: row.get(3)?,
                        conclusion: row.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        if task_id.is_some() {
            let entry = delivery.get_or_insert(CampaignDeliveryEvidence {
                branch: None,
                published_sha: None,
                pr_number: None,
                pr_url: None,
                pr_state: None,
                pr_head_sha: None,
                pr_head_ref: None,
                pr_base_branch: None,
                pr_merged: false,
            });
            entry.branch = task_branch;
            entry.published_sha = task_published_sha;
        }
        proposals.push(CampaignTask {
            id: proposal_id,
            key,
            repository_id,
            base_sha,
            title,
            instructions,
            acceptance: serde_json::from_str(&acceptance)?,
            acceptance_checks: serde_json::from_str(&acceptance_checks)?,
            authorization: TaskAuthorization {
                merge: merge_authorized,
            },
            dependencies: serde_json::from_str(&dependencies)?,
            corrective,
            resolves,
            assessment_trigger,
            task_id,
            task_status,
            task_candidate_sha,
            task_failure,
            delivery_configured,
            delivery_base_branch,
            required_checks,
            delivery,
            checks,
            head_checks,
        });
    }
    let mut statement = connection
        .prepare("SELECT id FROM campaign_checkpoints WHERE campaign_id = ?1 ORDER BY id")?;
    let checkpoints = statement
        .query_map([id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut statement = connection.prepare(
        "SELECT trigger, evidence_hash, status FROM campaign_notify_jobs \
         WHERE campaign_id = ?1 ORDER BY id",
    )?;
    let notifications = statement
        .query_map([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let notifications = notifications
        .into_iter()
        .map(|(trigger, evidence_hash, status)| {
            Ok(CampaignNotifyAttempt {
                trigger,
                evidence_hash,
                status: CodeJobStatus::parse(&status)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let assessment = connection
        .query_row(
            "SELECT trigger, evidence_hash, verdict, summary, accepted, created_at_ms \
             FROM campaign_assessments WHERE campaign_id = ?1 AND confirmed = 1 \
             ORDER BY created_at_ms DESC, trigger DESC LIMIT 1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?;
    let assessment = match assessment {
        Some((trigger, evidence_hash, verdict, summary, accepted, created_at_ms)) => {
            Some(CampaignAssessment {
                trigger,
                evidence_hash,
                verdict: CampaignVerdict::parse(&verdict)?,
                summary,
                accepted,
                created_at_ms,
            })
        }
        None => None,
    };
    Ok(Campaign {
        id: stored.0,
        repository_id: stored.1,
        anchor_sha: stored.2,
        goal: stored.3,
        status: CampaignStatus::parse(&stored.4)?,
        created_at_ms: stored.5,
        checkpoints,
        assessment,
        notifications,
        proposals,
    })
}

/// List every published Campaign in durable identifier order.
pub fn list_campaigns(connection: &Connection) -> Result<Vec<Campaign>> {
    campaign_snapshots(connection)
}

/// Load every published Campaign for level-triggered release decisions.
pub fn campaign_snapshots(connection: &Connection) -> Result<Vec<Campaign>> {
    let transaction = connection.unchecked_transaction()?;
    let mut statement = transaction.prepare("SELECT id FROM campaigns ORDER BY id")?;
    let ids = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let campaigns = ids
        .into_iter()
        .map(|id| load_campaign(&transaction, id))
        .collect::<Result<Vec<_>>>()?;
    transaction.commit()?;
    Ok(campaigns)
}

/// Load the exact host facts needed to release one ready Campaign proposal.
///
/// Returns `None` while the proposal is not the next ready release or has
/// already been admitted. Same-repository dependencies contribute the exact
/// integrated commit GitHub recorded for each merged predecessor; cross-repository
/// dependencies deliberately contribute none.
pub fn campaign_release(
    connection: &Connection,
    campaign_task_id: i64,
) -> Result<Option<CampaignRelease>> {
    let campaign_id = connection
        .query_row(
            "SELECT campaign_id FROM campaign_tasks WHERE id = ?1",
            [campaign_task_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .ok_or_else(|| {
            Error::not_found(format!("campaign task {campaign_task_id} does not exist"))
        })?;
    let campaign = load_campaign(connection, campaign_id)?;
    if !crate::reconcile::campaign_task_ready(&campaign, campaign_task_id) {
        return Ok(None);
    }
    let proposal = campaign
        .proposals
        .iter()
        .find(|proposal| proposal.id == campaign_task_id)
        .ok_or_else(|| {
            Error::internal(format!(
                "campaign task {campaign_task_id} disappeared from its campaign"
            ))
        })?;
    if proposal.task_id.is_some() {
        return Ok(None);
    }
    let mut same_repository_integrations = Vec::new();
    for dependency in &proposal.dependencies {
        let predecessors = crate::reconcile::campaign_effective_predecessors(
            &campaign,
            dependency,
            proposal.repository_id,
        );
        if predecessors.is_empty() {
            return Err(Error::internal(format!(
                "proposal {} has no delivered predecessor for {dependency}",
                proposal.key
            )));
        }
        for predecessor in predecessors {
            if predecessor.repository_id != proposal.repository_id {
                continue;
            }
            let task_id = predecessor.task_id.ok_or_else(|| {
                Error::internal(format!(
                    "same-repository predecessor {} is not released",
                    predecessor.key
                ))
            })?;
            let integrated_sha = connection
                .query_row(
                    "SELECT COALESCE(p.merge_commit_sha, t.candidate_sha) \
                     FROM tasks t LEFT JOIN pull_requests p ON p.task_id = t.id \
                     WHERE t.id = ?1",
                    [task_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "merged same-repository predecessor {} has no integrated commit",
                        predecessor.key
                    ))
                })?;
            same_repository_integrations.push(integrated_sha);
        }
    }
    same_repository_integrations.sort();
    same_repository_integrations.dedup();
    Ok(Some(CampaignRelease {
        campaign_task_id,
        key: proposal.key.clone(),
        repository_id: proposal.repository_id,
        base_sha: proposal.base_sha.clone(),
        title: proposal.title.clone(),
        instructions: proposal.instructions.clone(),
        acceptance: proposal.acceptance.clone(),
        acceptance_checks: proposal.acceptance_checks.clone(),
        authorization: proposal.authorization,
        delivery: get_delivery_settings(connection, proposal.repository_id)?,
        same_repository_integrations,
    }))
}

/// Release one ready Task proposal into a normal queued Task.
///
/// The transaction re-evaluates the pure Campaign decision over current durable
/// facts so a dependency that moved after the reconcile snapshot cannot release
/// a downstream Task early. `campaign_tasks.task_id` is the at-most-once
/// authority for one released Task per proposal.
pub fn release_campaign_task(
    connection: &mut Connection,
    campaign_task_id: i64,
) -> Result<Option<Task>> {
    release_campaign_task_at(connection, campaign_task_id, None)
}

/// Release one ready proposal at an exact already-verified integrated base.
///
/// The immutable proposal keeps its publication `base_sha`; only the admitted
/// Task records the host base that contains same-repository predecessor
/// integrations.
pub(crate) fn release_campaign_task_at(
    connection: &mut Connection,
    campaign_task_id: i64,
    integrated_base: Option<&str>,
) -> Result<Option<Task>> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(release) = campaign_release(&transaction, campaign_task_id)? else {
        transaction.commit()?;
        return Ok(None);
    };
    let base_sha = match (
        integrated_base,
        release.same_repository_integrations.is_empty(),
    ) {
        (Some(base_sha), _) => base_sha,
        (None, true) => release.base_sha.as_str(),
        (None, false) => {
            return Err(Error::invalid(format!(
                "campaign task {} requires an integrated base containing same-repository \
                 predecessor integrations",
                release.key
            )));
        }
    };
    let task = admit_task_contract_in(
        &transaction,
        &NewTask {
            repository_id: release.repository_id,
            base_sha: base_sha.to_owned(),
            title: release.title,
            instructions: release.instructions,
            acceptance: release.acceptance,
            acceptance_checks: release.acceptance_checks,
            authorization: release.authorization,
        },
    )?;
    transaction.execute(
        "UPDATE campaign_tasks SET task_id = ?1 WHERE id = ?2 AND task_id IS NULL",
        params![task.id, campaign_task_id],
    )?;
    transaction.commit()?;
    Ok(Some(task))
}

/// Append authorized corrective Task proposals to one published Goal.
///
/// Publication stays immutable: existing proposals are never rewritten. New
/// proposals may only target a repository already named by the Goal and may
/// claim merge authority only where the original Goal already carried it.
pub fn propose_campaign_tasks(
    connection: &mut Connection,
    campaign_id: i64,
    proposals: &[NewCampaignTask],
) -> Result<Campaign> {
    if proposals.is_empty() {
        return Err(Error::invalid(
            "corrective proposals must contain at least one proposal",
        ));
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} is {} and cannot admit corrective proposals",
            campaign.status.as_str()
        )));
    }
    let assessment = campaign.assessment.as_ref().ok_or_else(|| {
        Error::conflict(format!(
            "campaign {campaign_id} has no recorded assessment to correct"
        ))
    })?;
    if assessment.verdict != CampaignVerdict::Gaps {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} assessment is {} and does not request correction",
            assessment.verdict.as_str()
        )));
    }
    if assessment.evidence_hash != crate::reconcile::campaign_evidence_hash(&campaign) {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} assessment is stale; the evidence frontier changed"
        )));
    }
    let mut repositories = std::collections::HashSet::new();
    repositories.insert(campaign.repository_id);
    let mut merge_authority = std::collections::HashSet::new();
    let mut dependencies = std::collections::HashMap::new();
    for proposal in &campaign.proposals {
        if !proposal.corrective {
            repositories.insert(proposal.repository_id);
            if proposal.authorization.merge {
                merge_authority.insert(proposal.repository_id);
            }
        }
        dependencies.insert(proposal.key.clone(), proposal.dependencies.clone());
    }
    let attempt_keys = campaign
        .proposals
        .iter()
        .filter(|proposal| proposal.corrective && proposal.resolves.is_some())
        .map(|proposal| proposal.key.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut new_keys = std::collections::HashSet::new();
    let mut new_attempt_keys = std::collections::HashSet::new();
    for proposal in proposals {
        validate_text("proposal key", &proposal.key)?;
        validate_exact_sha("base_sha", &proposal.base_sha)?;
        if let Some(title) = &proposal.title {
            validate_text("title", title)?;
        }
        if let Some(instructions) = &proposal.instructions {
            validate_text("instructions", instructions)?;
        }
        normalize_acceptance(proposal.acceptance.clone())?;
        normalize_acceptance_checks(proposal.acceptance_checks.clone())?;
        if dependencies.contains_key(&proposal.key) || !new_keys.insert(proposal.key.clone()) {
            return Err(Error::invalid(format!(
                "proposal key {} is duplicated",
                proposal.key
            )));
        }
        if proposal.resolves.is_some() {
            new_attempt_keys.insert(proposal.key.clone());
        }
        if !repositories.contains(&proposal.repository_id) {
            return Err(Error::invalid(format!(
                "corrective proposal {} targets repository {} outside the Goal scope",
                proposal.key, proposal.repository_id
            )));
        }
        if proposal.authorization.merge && !merge_authority.contains(&proposal.repository_id) {
            return Err(Error::invalid(format!(
                "corrective proposal {} expands merge authority outside the Goal",
                proposal.key
            )));
        }
        if let Some(target_key) = &proposal.resolves {
            validate_text("resolves", target_key)?;
            if target_key == &proposal.key {
                return Err(Error::invalid(format!(
                    "proposal {} cannot resolve itself",
                    proposal.key
                )));
            }
            let target = campaign
                .proposals
                .iter()
                .find(|candidate| &candidate.key == target_key)
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "proposal {} resolves unknown proposal {target_key}",
                        proposal.key
                    ))
                })?;
            if target.corrective && target.resolves.is_some() {
                return Err(Error::invalid(format!(
                    "proposal {} must replace required work, not replacement attempt {target_key}",
                    proposal.key
                )));
            }
            if !crate::reconcile::campaign_proposal_replaceable(target) {
                return Err(Error::conflict(format!(
                    "proposal {} can only replace settled required work whose evidence is \
                     unsatisfied; {target_key} is {}",
                    proposal.key,
                    target
                        .task_status
                        .map_or("unreleased".to_owned(), |status| status.as_str().to_owned())
                )));
            }
            if target.repository_id != proposal.repository_id {
                return Err(Error::invalid(format!(
                    "proposal {} must resolve {target_key} in its original repository",
                    proposal.key
                )));
            }
            if proposal
                .dependencies
                .iter()
                .any(|dependency| dependency == target_key)
            {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on the gap it resolves",
                    proposal.key
                )));
            }
            if proposal.authorization.merge && !target.authorization.merge {
                return Err(Error::invalid(format!(
                    "proposal {} expands merge authority beyond {target_key}",
                    proposal.key
                )));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for dependency in &proposal.dependencies {
            validate_text("dependency", dependency)?;
            if !seen.insert(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} lists dependency {} more than once",
                    proposal.key, dependency
                )));
            }
            if dependency == &proposal.key {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on itself",
                    proposal.key
                )));
            }
        }
    }
    for proposal in proposals {
        for dependency in &proposal.dependencies {
            if attempt_keys.contains(dependency) || new_attempt_keys.contains(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on replacement attempt {dependency}",
                    proposal.key
                )));
            }
            if !dependencies.contains_key(dependency) && !new_keys.contains(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} depends on unknown proposal {}",
                    proposal.key, dependency
                )));
            }
        }
        dependencies.insert(proposal.key.clone(), proposal.dependencies.clone());
    }
    let mut visiting = std::collections::HashSet::new();
    let mut visited = std::collections::HashSet::new();
    for proposal in proposals {
        visit_campaign_dependencies(&proposal.key, &dependencies, &mut visiting, &mut visited)?;
    }
    for proposal in proposals {
        get_repository(&transaction, proposal.repository_id)?;
        let acceptance =
            serde_json::to_string(&normalize_acceptance(proposal.acceptance.clone())?)?;
        let acceptance_checks = serde_json::to_string(&normalize_acceptance_checks(
            proposal.acceptance_checks.clone(),
        )?)?;
        let dependencies = serde_json::to_string(&proposal.dependencies)?;
        transaction.execute(
            "INSERT INTO campaign_tasks \
                 (campaign_id, proposal_key, repository_id, base_sha, title, instructions, \
                  acceptance, acceptance_checks, merge_authorized, dependencies, corrective, \
                  resolves, assessment_trigger) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?12)",
            params![
                campaign_id,
                proposal.key,
                proposal.repository_id,
                proposal.base_sha,
                proposal.title,
                proposal.instructions,
                acceptance,
                acceptance_checks,
                i64::from(proposal.authorization.merge),
                dependencies,
                proposal.resolves,
                assessment.trigger
            ],
        )?;
    }
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

fn visit_campaign_dependencies(
    key: &str,
    dependencies: &std::collections::HashMap<String, Vec<String>>,
    visiting: &mut std::collections::HashSet<String>,
    visited: &mut std::collections::HashSet<String>,
) -> Result<()> {
    if visited.contains(key) {
        return Ok(());
    }
    if !visiting.insert(key.to_owned()) {
        return Err(Error::invalid(format!(
            "campaign dependency cycle includes proposal {key}"
        )));
    }
    if let Some(items) = dependencies.get(key) {
        for dependency in items {
            visit_campaign_dependencies(dependency, dependencies, visiting, visited)?;
        }
    }
    visiting.remove(key);
    visited.insert(key.to_owned());
    Ok(())
}

/// Whether one Task belongs to a terminally abandoned Campaign.
///
/// A Task in this state may keep observing its already dispatched delivery
/// outcome, but every new CodeJob, repair, wakeup, publication, or merge is
/// refused.
pub fn task_in_abandoned_campaign(connection: &Connection, task_id: i64) -> Result<bool> {
    let abandoned: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM campaign_tasks ct \
         JOIN campaigns c ON c.id = ct.campaign_id \
         WHERE ct.task_id = ?1 AND c.status = ?2)",
        params![task_id, ABANDONED],
        |row| row.get(0),
    )?;
    Ok(abandoned != 0)
}

/// Record terminal Campaign abandonment and cancel its withdrawable Tasks.
///
/// The status change and every member Task cancellation commit in one
/// transaction, so once abandonment is visible no new CodeJob, publication, or
/// merge can start for the Campaign. A Task whose merge request was already
/// dispatched cannot be withdrawn; its original candidate is restored so the
/// immutable merge outcome stays observable. Repeated abandonment returns the
/// current terminal Campaign without changing any durable fact.
pub fn abandon_campaign(connection: &mut Connection, campaign_id: i64) -> Result<Campaign> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    match campaign.status {
        CampaignStatus::Abandoned => {
            transaction.commit()?;
            return Ok(campaign);
        }
        CampaignStatus::Accepted => {
            return Err(Error::conflict(format!(
                "campaign {campaign_id} is accepted and cannot be abandoned"
            )));
        }
        CampaignStatus::Published => {}
    }
    transaction.execute(
        "UPDATE campaigns SET status = ?1 WHERE id = ?2 AND status = ?3",
        params![ABANDONED, campaign_id, PUBLISHED],
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1 \
         WHERE id IN (SELECT task_id FROM campaign_tasks \
                      WHERE campaign_id = ?2 AND task_id IS NOT NULL) \
           AND (status IN (?3, ?4) OR (status = ?5 AND delivery_pending = 1)) \
           AND NOT EXISTS (SELECT 1 FROM delivery_jobs dj \
                           WHERE dj.task_id = tasks.id AND dj.kind = ?6 \
                             AND dj.dispatched = 1 AND dj.status IN (?7, ?8, ?9))",
        params![
            CANCELLED,
            campaign_id,
            ADMITTED,
            AWAITING_DECISION,
            CHECKED,
            MERGE,
            RUNNING,
            INTERRUPTED,
            SUCCEEDED
        ],
    )?;
    transaction.execute(
        "UPDATE tasks SET candidate_sha = (\
             SELECT expected_sha FROM delivery_jobs dj \
             WHERE dj.task_id = tasks.id AND dj.kind = ?2 AND dj.dispatched = 1 \
               AND dj.status IN (?3, ?4, ?5) ORDER BY dj.id DESC LIMIT 1) \
         WHERE id IN (SELECT task_id FROM campaign_tasks \
                      WHERE campaign_id = ?1 AND task_id IS NOT NULL) \
           AND EXISTS (SELECT 1 FROM delivery_jobs dj \
                       WHERE dj.task_id = tasks.id AND dj.kind = ?2 \
                         AND dj.dispatched = 1 AND dj.status IN (?3, ?4, ?5))",
        params![
            campaign_id,
            DeliveryJobKind::Merge.as_str(),
            RUNNING,
            INTERRUPTED,
            SUCCEEDED
        ],
    )?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

/// Record one explicit assessment checkpoint for the current frontier.
pub fn checkpoint_campaign(connection: &mut Connection, campaign_id: i64) -> Result<Campaign> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} is {} and cannot checkpoint",
            campaign.status.as_str()
        )));
    }
    transaction.execute(
        "INSERT INTO campaign_checkpoints (campaign_id, created_at_ms) VALUES (?1, ?2)",
        params![campaign_id, created_at_ms],
    )?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

/// The host wake command that serves this Campaign's anchor repository.
pub fn campaign_wake_command(connection: &Connection, campaign_id: i64) -> Result<Option<String>> {
    let campaign = load_campaign(connection, campaign_id)?;
    let anchor = get_delivery_settings(connection, campaign.repository_id)?;
    if let Some(command) = anchor.and_then(|settings| settings.wake_command) {
        return Ok(Some(command));
    }
    for proposal in &campaign.proposals {
        if let Some(command) = get_delivery_settings(connection, proposal.repository_id)?
            .and_then(|settings| settings.wake_command)
        {
            return Ok(Some(command));
        }
    }
    Ok(None)
}

/// Create one deduplicated Campaign assessment wakeup for the exact trigger
/// observed by the caller.
///
/// The transaction re-evaluates the pure decision over current durable facts.
/// A stale snapshot whose expected trigger no longer matches starts nothing,
/// so it cannot leave an orphan `running` notification behind.
pub fn start_campaign_notify_job(
    connection: &mut Connection,
    campaign_id: i64,
    expected_trigger: &str,
) -> Result<Option<CampaignNotifyJob>> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    let crate::reconcile::CampaignDecision::StartAssessment {
        campaign_id: decision_campaign,
        trigger,
    } = crate::reconcile::decide_campaign(&campaign)
    else {
        return Ok(None);
    };
    if decision_campaign != campaign_id || trigger != expected_trigger {
        return Ok(None);
    }
    let evidence_hash = crate::reconcile::campaign_evidence_hash(&campaign);
    let mut proposals = campaign.proposals.clone();
    for proposal in &mut proposals {
        proposal.checks.truncate(MAX_NOTIFY_LOCAL_CHECKS);
        for check in &mut proposal.checks {
            check.output =
                truncate_text(std::mem::take(&mut check.output), MAX_NOTIFY_CHECK_OUTPUT);
        }
        proposal.head_checks.truncate(MAX_NOTIFY_LOCAL_CHECKS);
    }
    let payload = CampaignNotifyPayload {
        campaign_id,
        goal: campaign.goal.clone(),
        trigger: trigger.clone(),
        evidence_hash: evidence_hash.clone(),
        anchor_sha: campaign.anchor_sha.clone(),
        proposals,
    };
    let payload = serde_json::to_string(&payload)?;
    if let Err(error) = transaction.execute(
        "INSERT INTO campaign_notify_jobs \
             (campaign_id, trigger, evidence_hash, status, payload, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            campaign_id,
            trigger,
            evidence_hash,
            CodeJobStatus::Running.as_str(),
            payload,
            created_at_ms
        ],
    ) {
        return Err(match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict(format!(
                    "a campaign wakeup is already recorded for {trigger}"
                ))
            }
            _ => Error::Database(error),
        });
    }
    let job = get_campaign_notify_job(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(Some(job))
}

pub fn get_campaign_notify_job(connection: &Connection, id: i64) -> Result<CampaignNotifyJob> {
    let stored = connection
        .query_row(
            "SELECT id, campaign_id, trigger, evidence_hash, status, payload, failure, \
                    created_at_ms, finished_at_ms \
             FROM campaign_notify_jobs WHERE id = ?1",
            [id],
            stored_campaign_notify_job_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("campaign notify job {id} does not exist")))?;
    stored.into_job()
}

pub fn list_campaign_notify_jobs(
    connection: &Connection,
    campaign_id: i64,
) -> Result<Vec<CampaignNotifyJob>> {
    let mut statement = connection.prepare(
        "SELECT id, campaign_id, trigger, evidence_hash, status, payload, failure, \
                created_at_ms, finished_at_ms \
         FROM campaign_notify_jobs WHERE campaign_id = ?1 ORDER BY id",
    )?;
    let rows = statement
        .query_map([campaign_id], stored_campaign_notify_job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(StoredCampaignNotifyJob::into_job)
        .collect()
}

/// Finish one Campaign wakeup. A failed wakeup never accepts the Goal.
pub fn finish_campaign_notify_job(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    failure: Option<&str>,
) -> Result<CampaignNotifyJob> {
    if status == CodeJobStatus::Running {
        return Err(Error::internal(
            "cannot finish a campaign notify job as running",
        ));
    }
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_campaign_notify_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "campaign notify job {job_id} is already terminal"
        )));
    }
    transaction.execute(
        "UPDATE campaign_notify_jobs SET status = ?1, failure = ?2, finished_at_ms = ?3 \
         WHERE id = ?4",
        params![status.as_str(), failure, finished_at_ms, job_id],
    )?;
    if status == CodeJobStatus::Succeeded {
        confirm_pending_campaign_assessment(&transaction, &job)?;
    }
    let job = get_campaign_notify_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Confirm an assessment submitted synchronously by a successful wake command.
///
/// Acceptance and corrective authority remain unavailable while the wakeup is
/// running. They only become durable when the wake succeeds and the exact
/// evidence still matches the delivered frontier.
fn confirm_pending_campaign_assessment(
    connection: &Connection,
    job: &CampaignNotifyJob,
) -> Result<()> {
    let campaign = load_campaign(connection, job.campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Ok(());
    }
    if crate::reconcile::campaign_evidence_hash(&campaign) != job.evidence_hash {
        return Ok(());
    }
    let verdict = connection
        .query_row(
            "SELECT verdict FROM campaign_assessments \
             WHERE campaign_id = ?1 AND trigger = ?2 AND evidence_hash = ?3 AND confirmed = 0",
            params![job.campaign_id, job.trigger, job.evidence_hash],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(verdict) = verdict else {
        return Ok(());
    };
    let accepted = verdict == SATISFIED && crate::reconcile::campaign_evidence_satisfied(&campaign);
    connection.execute(
        "UPDATE campaign_assessments SET confirmed = 1, accepted = ?1 \
         WHERE campaign_id = ?2 AND trigger = ?3",
        params![i64::from(accepted), job.campaign_id, job.trigger],
    )?;
    if accepted {
        connection.execute(
            "UPDATE campaigns SET status = ?1 WHERE id = ?2 AND status = ?3",
            params![ACCEPTED, job.campaign_id, PUBLISHED],
        )?;
    }
    Ok(())
}

/// Mark Campaign wakeups interrupted by a prior daemon instance.
pub fn mark_running_campaign_notify_jobs_interrupted(connection: &mut Connection) -> Result<()> {
    let finished_at_ms = now_ms()?;
    connection.execute(
        "UPDATE campaign_notify_jobs SET status = ?1, finished_at_ms = ?2 WHERE status = ?3",
        params![INTERRUPTED, finished_at_ms, CodeJobStatus::Running.as_str()],
    )?;
    Ok(())
}

/// Record the orchestrator's verdict for one confirmed Campaign wakeup.
///
/// The verdict is bound to the exact evidence delivered to the orchestrator.
/// The Goal only reaches `accepted` when the verdict is `satisfied` and the
/// deterministic evidence checks agree at recording time.
pub fn record_campaign_assessment(
    connection: &mut Connection,
    campaign_id: i64,
    trigger: Option<&str>,
    verdict: CampaignVerdict,
    summary: &str,
) -> Result<Campaign> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} is {} and cannot be assessed",
            campaign.status.as_str()
        )));
    }
    let evidence_hash = crate::reconcile::campaign_evidence_hash(&campaign);
    let (trigger, notification_evidence, notification_status) = match trigger {
        Some(trigger) => transaction
            .query_row(
                "SELECT trigger, evidence_hash, status FROM campaign_notify_jobs \
                 WHERE campaign_id = ?1 AND trigger = ?2 AND status IN (?3, ?4)",
                params![
                    campaign_id,
                    trigger,
                    CodeJobStatus::Running.as_str(),
                    CodeJobStatus::Succeeded.as_str()
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?,
        None => transaction
            .query_row(
                "SELECT trigger, evidence_hash, status FROM campaign_notify_jobs \
                 WHERE campaign_id = ?1 AND status IN (?2, ?3) AND evidence_hash = ?4 \
                 ORDER BY id DESC LIMIT 1",
                params![
                    campaign_id,
                    CodeJobStatus::Running.as_str(),
                    CodeJobStatus::Succeeded.as_str(),
                    evidence_hash
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?,
    }
    .ok_or_else(|| {
        Error::conflict(format!(
            "campaign {campaign_id} has no running or confirmed wakeup for the requested evidence"
        ))
    })?;
    if notification_evidence != evidence_hash {
        return Err(Error::conflict(format!(
            "assessment for campaign {campaign_id} is stale; the evidence frontier changed"
        )));
    }
    let confirmed = notification_status == CodeJobStatus::Succeeded.as_str();
    let trigger_matches = trigger == format!("frontier:{evidence_hash}")
        || trigger
            .strip_prefix("checkpoint:")
            .is_some_and(|rest| rest.ends_with(&format!(":{evidence_hash}")));
    if !trigger_matches {
        return Err(Error::conflict(format!(
            "assessment trigger {trigger} does not match the current campaign evidence"
        )));
    }
    let accepted = confirmed
        && verdict == CampaignVerdict::Satisfied
        && crate::reconcile::campaign_evidence_satisfied(&campaign);
    let summary = truncate_text(summary.to_owned(), MAX_CAMPAIGN_ASSESSMENT_SUMMARY);
    if let Err(error) = transaction.execute(
        "INSERT INTO campaign_assessments \
             (campaign_id, trigger, evidence_hash, verdict, summary, accepted, confirmed, \
              created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            campaign_id,
            trigger,
            evidence_hash,
            verdict.as_str(),
            summary,
            i64::from(accepted),
            i64::from(confirmed),
            created_at_ms
        ],
    ) {
        return Err(match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict(format!(
                    "an assessment is already recorded for campaign {campaign_id} at {trigger}"
                ))
            }
            _ => Error::Database(error),
        });
    }
    if accepted {
        transaction.execute(
            "UPDATE campaigns SET status = ?1 WHERE id = ?2 AND status = ?3",
            params![ACCEPTED, campaign_id, PUBLISHED],
        )?;
    }
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

struct StoredCampaignNotifyJob {
    id: i64,
    campaign_id: i64,
    trigger: String,
    evidence_hash: String,
    status: String,
    payload: String,
    failure: Option<String>,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
}

fn stored_campaign_notify_job_row(row: &Row<'_>) -> rusqlite::Result<StoredCampaignNotifyJob> {
    Ok(StoredCampaignNotifyJob {
        id: row.get(0)?,
        campaign_id: row.get(1)?,
        trigger: row.get(2)?,
        evidence_hash: row.get(3)?,
        status: row.get(4)?,
        payload: row.get(5)?,
        failure: row.get(6)?,
        created_at_ms: row.get(7)?,
        finished_at_ms: row.get(8)?,
    })
}

impl StoredCampaignNotifyJob {
    fn into_job(self) -> Result<CampaignNotifyJob> {
        Ok(CampaignNotifyJob {
            id: self.id,
            campaign_id: self.campaign_id,
            trigger: self.trigger,
            evidence_hash: self.evidence_hash,
            status: CodeJobStatus::parse(&self.status)?,
            payload: serde_json::from_str(&self.payload)?,
            failure: self.failure,
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use rusqlite::params;
    use tempfile::TempDir;

    use crate::store::test_support::*;
    use crate::store::*;

    #[test]
    fn publishes_a_campaign_and_releases_same_repository_dependents_after_merge() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-repository").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("after", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        assert_eq!(campaign.goal, "deliver the campaign goal");
        assert_eq!(campaign.anchor_sha, SHA);
        assert!(campaign.proposals[0].task_id.is_none());
        assert!(campaign.proposals[1].task_id.is_none());
        assert!(crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[0].id
        ));

        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release root")
            .expect("root released");
        assert_eq!(root.status, TaskStatus::Admitted);
        assert!(
            release_campaign_task(&mut connection, campaign.proposals[0].id)
                .expect("deduplicated release")
                .is_none()
        );
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        super::record_pull_request(
            &mut connection,
            root.id,
            &PullRequestFact {
                number: 9,
                url: "https://example.invalid/pull/9".to_owned(),
                state: "closed".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: "usine/test/task-1".to_owned(),
                base_branch: "main".to_owned(),
                merged: true,
                merge_commit_sha: Some(REPAIRED.to_owned()),

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("merged pull request");
        super::mark_task_merged(&mut connection, root.id, None).expect("merged");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.proposals[0].task_status, Some(TaskStatus::Merged));
        let release = super::campaign_release(&connection, campaign.proposals[1].id)
            .expect("release facts")
            .expect("dependent is ready");
        assert_eq!(release.base_sha, SHA);
        assert_eq!(release.same_repository_integrations, vec![REPAIRED]);
        assert!(crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[1].id
        ));
        assert!(matches!(
            release_campaign_task(&mut connection, campaign.proposals[1].id),
            Err(crate::error::Error::Invalid(_))
        ));
        let after = super::release_campaign_task_at(
            &mut connection,
            campaign.proposals[1].id,
            Some(CANDIDATE),
        )
        .expect("release dependent")
        .expect("dependent released");
        assert_eq!(after.status, TaskStatus::Admitted);
        assert_eq!(after.base_sha, CANDIDATE);
        assert_eq!(after.acceptance, vec!["after is accepted".to_owned()]);
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[1].base_sha, SHA,
            "the immutable proposal keeps its publication base"
        );
        assert_eq!(
            campaign.proposals[1].task_status,
            Some(TaskStatus::Admitted)
        );
    }

    #[test]
    fn a_cross_repository_dependent_releases_at_reviewed_pr() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let first =
            register_repository(&mut connection, "/tmp/usine-campaign-first").expect("first");
        let second =
            register_repository(&mut connection, "/tmp/usine-campaign-second").expect("second");
        set_delivery_settings(
            &mut connection,
            first.id,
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
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                first.id,
                vec![
                    proposal("root", first.id, Vec::new()),
                    proposal("after", second.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release root")
            .expect("root released");
        let job =
            start_code_job(&mut connection, first.id, root.id, SHA, "namespace").expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        super::mark_task_reviewed_pr(&mut connection, root.id).expect("reviewed PR");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[0].task_status,
            Some(TaskStatus::ReviewedPr)
        );
        assert!(crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[1].id
        ));
        let after = release_campaign_task(&mut connection, campaign.proposals[1].id)
            .expect("release dependent")
            .expect("dependent released");
        assert_eq!(after.repository_id, second.id);
        assert_eq!(after.status, TaskStatus::Admitted);
        assert_eq!(
            after.base_sha, SHA,
            "cross-repository predecessors do not change the dependent base"
        );
    }

    #[test]
    fn a_later_reviewed_pr_after_a_failed_wakeup_satisfies_the_campaign() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository = register_repository(&mut connection, "/tmp/usine-campaign-failed-wakeup")
            .expect("repo");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "owner".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: Vec::new(),
                wake_command: None,
                merge_method: Default::default(),
            },
        )
        .expect("delivery settings");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let task = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("released");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("verified candidate");
        let branch = get_task(&connection, task.id)
            .expect("task")
            .branch
            .expect("branch");
        record_published_pull_request(
            &mut connection,
            task.id,
            CANDIDATE,
            &PullRequestFact {
                number: 12,
                url: "https://example.invalid/pull/12".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                merged: false,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("published pull request");
        upsert_review(
            &mut connection,
            task.id,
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
        let wakeup = start_notify_job(&mut connection, repository.id, task.id, CANDIDATE, 5)
            .expect("notify")
            .expect("wakeup");
        finish_notify_job(
            &mut connection,
            wakeup.id,
            CodeJobStatus::Failed,
            Some("wake failed"),
        )
        .expect("failed wakeup");
        let task = get_task(&connection, task.id).expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert!(task.failure.is_none(), "wake diagnostics stay on attempts");
        assert_eq!(
            list_notify_jobs(&connection, task.id).expect("attempts")[0]
                .failure
                .as_deref(),
            Some("wake failed")
        );
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(!crate::reconcile::campaign_evidence_satisfied(&campaign));
        // A Task written by an earlier attempt must not carry its wake
        // diagnostic into the settled reviewed PR.
        connection
            .execute(
                "UPDATE tasks SET failure = 'stale wake diagnostic' WHERE id = ?1",
                [task.id],
            )
            .expect("legacy diagnostic");

        upsert_review(
            &mut connection,
            task.id,
            &ReviewFact {
                review_id: 6,
                sha: CANDIDATE.to_owned(),
                state: "APPROVED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "approved".to_owned(),
                submitted_at: Some("2026-01-02T00:00:00Z".to_owned()),
            },
        )
        .expect("later approval");
        mark_task_reviewed_pr(&mut connection, task.id).expect("reviewed PR");

        let task = get_task(&connection, task.id).expect("task");
        assert_eq!(task.status, TaskStatus::ReviewedPr);
        assert!(task.failure.is_none());
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(campaign.proposals[0].task_failure.is_none());
        assert!(
            crate::reconcile::campaign_evidence_satisfied(&campaign),
            "the later approval supplies the Campaign's exact reviewed PR evidence"
        );
    }

    #[test]
    fn campaign_publication_rejects_invalid_dependency_graphs() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-invalid").expect("repo");

        let cycle = campaign_plan(
            repository.id,
            vec![
                proposal("first", repository.id, vec!["second"]),
                proposal("second", repository.id, vec!["first"]),
            ],
        );
        assert!(matches!(
            publish_campaign(&mut connection, &cycle),
            Err(crate::error::Error::Invalid(_))
        ));

        let unknown = campaign_plan(
            repository.id,
            vec![proposal("first", repository.id, vec!["missing"])],
        );
        assert!(matches!(
            publish_campaign(&mut connection, &unknown),
            Err(crate::error::Error::Invalid(_))
        ));

        let duplicate = campaign_plan(
            repository.id,
            vec![
                proposal("first", repository.id, Vec::new()),
                proposal("first", repository.id, Vec::new()),
            ],
        );
        assert!(matches!(
            publish_campaign(&mut connection, &duplicate),
            Err(crate::error::Error::Invalid(_))
        ));

        let mut blank_goal = campaign_plan(repository.id, Vec::new());
        blank_goal.goal = "   ".to_owned();
        assert!(matches!(
            publish_campaign(&mut connection, &blank_goal),
            Err(crate::error::Error::Invalid(_))
        ));
        assert!(get_campaign(&connection, 1).is_err());
    }

    #[test]
    fn campaign_publication_has_no_hidden_proposal_quota() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-many").expect("repo");
        let proposals = (0..64)
            .map(|index| proposal(&format!("task-{index}"), repository.id, Vec::new()))
            .collect();
        let campaign = publish_campaign(&mut connection, &campaign_plan(repository.id, proposals))
            .expect("campaign");
        assert_eq!(campaign.proposals.len(), 64);

        let mut released = 0;
        loop {
            let campaign = get_campaign(&connection, campaign.id).expect("campaign");
            let Some(campaign_task_id) = campaign
                .proposals
                .iter()
                .find(|proposal| crate::reconcile::campaign_task_ready(&campaign, proposal.id))
                .map(|proposal| proposal.id)
            else {
                break;
            };
            assert!(
                release_campaign_task(&mut connection, campaign_task_id)
                    .expect("release")
                    .is_some()
            );
            released += 1;
        }
        assert_eq!(released, 64);
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(
            campaign
                .proposals
                .iter()
                .all(|proposal| proposal.task_id.is_some())
        );
    }

    #[test]
    fn releases_an_independent_ready_proposal_without_ordering_rank() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-order").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("first", repository.id, Vec::new()),
                    proposal("second", repository.id, Vec::new()),
                ],
            ),
        )
        .expect("campaign");
        let release = super::campaign_release(&connection, campaign.proposals[1].id)
            .expect("release facts")
            .expect("the selected proposal is independently ready");
        assert_eq!(release.campaign_task_id, campaign.proposals[1].id);
        let task = release_campaign_task(&mut connection, campaign.proposals[1].id)
            .expect("release second")
            .expect("second released");
        assert_eq!(task.acceptance, vec!["second is accepted".to_owned()]);
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(campaign.proposals[0].task_id.is_none());
        assert_eq!(
            campaign.proposals[1].task_status,
            Some(TaskStatus::Admitted)
        );
    }

    #[test]
    fn campaign_assessment_accepts_only_confirmed_satisfied_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (repository, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-assessment");
        assert_eq!(task.status, TaskStatus::Checked);
        let crate::reconcile::CampaignDecision::StartAssessment {
            campaign_id,
            trigger,
        } = crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the settled frontier must request an assessment");
        };
        assert_eq!(campaign_id, campaign.id);
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("assessment wakeup");
        assert_eq!(job.trigger, trigger);
        assert_eq!(
            job.payload.proposals[0].task_candidate_sha.as_deref(),
            Some(CANDIDATE)
        );
        assert!(
            start_campaign_notify_job(&mut connection, campaign.id, &trigger)
                .expect("deduplicated notify")
                .is_none(),
            "one wakeup per exact evidence frontier"
        );
        let pending = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "every proposal is delivered",
        )
        .expect("synchronous assessment");
        assert_eq!(pending.status, CampaignStatus::Published);
        assert!(pending.assessment.is_none());
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = get_campaign(&connection, campaign.id).expect("confirmed campaign");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert!(
            campaign
                .assessment
                .as_ref()
                .is_some_and(|done| done.accepted)
        );
        assert_eq!(
            crate::reconcile::decide_campaign(&campaign),
            crate::reconcile::CampaignDecision::Idle
        );
        assert_eq!(
            get_task(&connection, task.id).expect("task").status,
            TaskStatus::Checked,
            "acceptance belongs to the Campaign, not the delivered Task"
        );
        assert_eq!(repository.id, campaign.repository_id);
    }

    #[test]
    fn a_failed_wake_never_confirms_an_assessment_or_correction() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (repository, campaign, _task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-failed-sync");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        let pending = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "remaining work is still required",
        )
        .expect("synchronous assessment");
        assert_eq!(pending.status, CampaignStatus::Published);
        assert!(pending.assessment.is_none());
        finish_campaign_notify_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some("wake command failed"),
        )
        .expect("failed wakeup");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(campaign.assessment.is_none());
        assert!(matches!(
            propose_campaign_tasks(
                &mut connection,
                campaign.id,
                &[proposal("remaining", repository.id, Vec::new())]
            ),
            Err(crate::error::Error::Conflict(_))
        ));
    }

    #[test]
    fn a_synchronous_assessment_cannot_accept_changed_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_repository, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-sync-stale");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "satisfied before the wake returned",
        )
        .expect("synchronous assessment");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                params![SHA, task.id],
            )
            .expect("move evidence");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(campaign.assessment.is_none());
    }

    #[test]
    fn a_satisfied_verdict_cannot_substitute_for_changed_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_repository, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-stale-evidence");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("started");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                params![SHA, task.id],
            )
            .expect("move evidence");
        assert!(matches!(
            record_campaign_assessment(
                &mut connection,
                campaign.id,
                Some(&trigger),
                CampaignVerdict::Satisfied,
                "stale",
            ),
            Err(crate::error::Error::Conflict(_))
        ));
        assert_eq!(
            get_campaign(&connection, campaign.id)
                .expect("campaign")
                .status,
            CampaignStatus::Published
        );
    }

    #[test]
    fn a_checkpoint_requests_a_fresh_assessment_of_unchanged_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-checkpoint").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        assert_eq!(
            crate::reconcile::decide_campaign(&campaign),
            crate::reconcile::CampaignDecision::Idle,
            "an unreleased frontier does not wake the orchestrator"
        );
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("checkpoint must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("checkpoint wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "no delivery yet",
        )
        .expect("gaps assessment");
        assert_eq!(campaign.status, CampaignStatus::Published);
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        assert!(matches!(
            crate::reconcile::decide_campaign(&campaign),
            crate::reconcile::CampaignDecision::StartAssessment { trigger, .. }
                if trigger.starts_with("checkpoint:")
        ));
    }

    #[test]
    fn a_stale_expected_trigger_never_inserts_a_running_wakeup() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_repository, campaign, _task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-stale-trigger");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        assert!(
            start_campaign_notify_job(&mut connection, campaign.id, &trigger)
                .expect("stale claim")
                .is_none(),
            "a snapshot for the old frontier must not start a wakeup"
        );
        assert!(
            list_campaign_notify_jobs(&connection, campaign.id)
                .expect("notifications")
                .is_empty(),
            "the stale claim must leave no orphan running notification"
        );
    }

    #[test]
    fn post_delivery_configuration_does_not_change_bound_task_requirements() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-bound").expect("repo");
        let old = DeliverySettings {
            owner: "acme".to_owned(),
            name: "widgets".to_owned(),
            base_branch: "main".to_owned(),
            trusted_reviewers: vec!["compte-rendu".to_owned()],
            checks: vec!["old-check".to_owned()],
            wake_command: None,
            merge_method: Default::default(),
        };
        set_delivery_settings(&mut connection, repository.id, &old).expect("old delivery");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let task = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("released");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("verified candidate");
        let branch = get_task(&connection, task.id)
            .expect("verified task")
            .branch
            .expect("task branch");
        record_published_pull_request(
            &mut connection,
            task.id,
            CANDIDATE,
            &PullRequestFact {
                number: 9,
                url: "https://github.com/acme/widgets/pull/9".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: branch.clone(),
                base_branch: "main".to_owned(),
                base_sha: String::new(),
                mergeable_state: None,
                merged: false,
                merge_commit_sha: None,
            },
        )
        .expect("published PR");
        replace_observations(
            &mut connection,
            task.id,
            CANDIDATE,
            &[],
            &[],
            &[CheckFact {
                sha: CANDIDATE.to_owned(),
                name: "old-check".to_owned(),
                run_id: 1,
                check_suite_id: 0,
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
            }],
        )
        .expect("old check");
        super::mark_task_reviewed_pr(&mut connection, task.id).expect("reviewed PR");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                checks: vec!["new-check".to_owned()],
                ..old
            },
        )
        .expect("new delivery");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[0].required_checks,
            vec!["old-check".to_owned()]
        );
        assert!(
            crate::reconcile::campaign_evidence_satisfied(&campaign),
            "the Task keeps the checks bound when it was delivered"
        );
        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &[])
            .expect("missing check");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(&campaign),
            "a missing selected check is not a passing run"
        );
        let passing = [CheckFact {
            sha: CANDIDATE.to_owned(),
            name: "old-check".to_owned(),
            run_id: 1,
            check_suite_id: 0,
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
        }];
        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &passing)
            .expect("restored check");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the delivered frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("assessment wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let failing = [CheckFact {
            conclusion: Some("failure".to_owned()),
            ..passing[0].clone()
        }];
        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &failing)
            .expect("failing check");
        assert!(matches!(
            record_campaign_assessment(
                &mut connection,
                campaign.id,
                Some(&trigger),
                CampaignVerdict::Satisfied,
                "the selected check changed",
            ),
            Err(crate::error::Error::Conflict(_))
        ));

        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &passing)
            .expect("restored passing check");
        let refreshed = super::refresh_campaign_observation(
            &mut connection,
            task.id,
            Some(CANDIDATE),
            SHA,
            &[CheckFact {
                sha: SHA.to_owned(),
                name: "old-check".to_owned(),
                run_id: 2,
                check_suite_id: 0,
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
            }],
            &PullRequestFact {
                number: 9,
                url: "https://github.com/acme/widgets/pull/9".to_owned(),
                state: "open".to_owned(),
                head_sha: SHA.to_owned(),
                head_ref: branch.clone(),
                base_branch: "main".to_owned(),
                merged: false,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("refresh reviewed PR");
        assert!(refreshed);
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("refreshed campaign")
            ),
            "a moved reviewed PR head is not accepted evidence"
        );
        assert!(matches!(
            record_campaign_assessment(
                &mut connection,
                campaign.id,
                Some(&trigger),
                CampaignVerdict::Satisfied,
                "the pull request moved",
            ),
            Err(crate::error::Error::Conflict(_))
        ));
        let mut merged_externally = PullRequestFact {
            number: 9,
            url: "https://github.com/acme/widgets/pull/9".to_owned(),
            state: "closed".to_owned(),
            head_sha: CANDIDATE.to_owned(),
            head_ref: branch.clone(),
            base_branch: "main".to_owned(),
            merged: true,
            merge_commit_sha: None,

            base_sha: String::new(),
            mergeable_state: None,
        };
        assert!(
            super::refresh_campaign_observation(
                &mut connection,
                task.id,
                Some(CANDIDATE),
                CANDIDATE,
                &passing,
                &merged_externally,
            )
            .expect("external merge refresh")
        );
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(
            crate::reconcile::campaign_evidence_satisfied(&campaign),
            "an exact terminal reviewed_pr that later merged is valid delivery evidence"
        );
        assert!(
            !get_task(&connection, task.id)
                .expect("task")
                .authorization
                .merge,
            "external merge evidence does not grant merge authority"
        );
        merged_externally.base_branch = "other".to_owned();
        assert!(
            super::refresh_campaign_observation(
                &mut connection,
                task.id,
                Some(CANDIDATE),
                CANDIDATE,
                &passing,
                &merged_externally,
            )
            .expect("retargeted refresh")
        );
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("retargeted campaign")
            ),
            "a retargeted base branch is not accepted delivery evidence"
        );
        merged_externally.base_branch = "main".to_owned();
        merged_externally.head_ref = "other".to_owned();
        assert!(
            super::refresh_campaign_observation(
                &mut connection,
                task.id,
                Some(CANDIDATE),
                CANDIDATE,
                &passing,
                &merged_externally,
            )
            .expect("retargeted branch refresh")
        );
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("retargeted branch campaign")
            ),
            "a retargeted head branch is not accepted delivery evidence"
        );
        merged_externally.head_ref = branch;
        super::refresh_campaign_observation(
            &mut connection,
            task.id,
            Some(CANDIDATE),
            CANDIDATE,
            &passing,
            &merged_externally,
        )
        .expect("restored merge refresh");
        let campaign = get_campaign(&connection, campaign.id).expect("merged campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the externally merged frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("external merge wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the terminal reviewed_pr later merged externally",
        )
        .expect("external merge assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        let accepted_task = get_task(&connection, task.id).expect("accepted task");
        assert_eq!(accepted_task.status, TaskStatus::ReviewedPr);
        assert!(
            !accepted_task.authorization.merge,
            "accepting external merge evidence grants no merge permission"
        );
        connection
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![TaskStatus::Merged.as_str(), task.id],
            )
            .expect("merged task");
        assert!(
            super::campaign_delivery_observations(&connection, campaign.id)
                .expect("campaign observations")
                .is_empty(),
            "merged deliveries are immutable and are not reread"
        );
    }

    #[test]
    fn a_satisfied_verdict_without_settled_evidence_never_accepts() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-unsettled").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("checkpoint must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("checkpoint wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the orchestrator claims success",
        )
        .expect("assessment recorded");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(
            campaign
                .assessment
                .as_ref()
                .is_some_and(|done| !done.accepted),
            "the verdict cannot substitute for missing exact-SHA evidence"
        );
    }

    #[test]
    fn campaign_evidence_uses_the_retained_candidate_after_a_failed_manual_follow_up() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-follow-up");
        local_check_evidence(&connection, task.id);
        let failed = fail_manual_follow_up(&mut connection, task.id);

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let proposal = &campaign.proposals[0];
        assert_eq!(proposal.task_candidate_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(proposal.checks.len(), 1);
        assert_eq!(proposal.checks[0].id, "acceptance");
        assert_eq!(proposal.checks[0].status, CheckStatus::Passed);
        assert!(crate::reconcile::campaign_evidence_satisfied(&campaign));

        let latest = latest_code_job_for_task(&connection, task.id)
            .expect("latest job")
            .expect("failed follow-up remains in history");
        assert_eq!(latest.id, failed.id);
        assert_eq!(latest.checks, [failed_project_check()]);
        assert_eq!(latest.failure.as_deref(), Some("verification failed"));
    }

    #[test]
    fn verified_corrective_work_resolves_only_its_assessed_failed_gap() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let first =
            register_repository(&mut connection, "/tmp/usine-campaign-corrective").expect("first");
        let second =
            register_repository(&mut connection, "/tmp/usine-campaign-outside").expect("second");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(first.id, vec![proposal("root", first.id, Vec::new())]),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job =
            start_code_job(&mut connection, first.id, root.id, SHA, "namespace").expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some(STALE),
            &[failed_project_check()],
            Some("verification failed"),
            false,
        )
        .expect("failed code job");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[0].task_candidate_sha.as_deref(),
            Some(STALE)
        );
        assert_eq!(campaign.proposals[0].checks, [failed_project_check()]);
        let mut premature = proposal("premature", first.id, Vec::new());
        premature.resolves = Some("root".to_owned());
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[premature]),
            Err(crate::error::Error::Conflict(_))
        ));
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the failed frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("assessment wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the root failed",
        )
        .expect("gaps assessment");

        let mut outside = proposal("outside", second.id, Vec::new());
        outside.resolves = Some("root".to_owned());
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[outside]),
            Err(crate::error::Error::Invalid(_))
        ));
        let mut expanded = proposal("expanded", first.id, Vec::new());
        expanded.authorization.merge = true;
        expanded.resolves = Some("root".to_owned());
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[expanded]),
            Err(crate::error::Error::Invalid(_))
        ));
        let mut attempt = proposal("attempt", first.id, Vec::new());
        attempt.resolves = Some("root".to_owned());
        let dependent = proposal("depends-attempt", first.id, vec!["attempt"]);
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[attempt, dependent]),
            Err(crate::error::Error::Invalid(_))
        ));
        let mut corrective = proposal("corrective", first.id, Vec::new());
        corrective.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[corrective])
            .expect("corrective proposal");
        let proposal = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "corrective")
            .expect("appended proposal");
        assert!(proposal.corrective);
        assert_eq!(proposal.resolves.as_deref(), Some("root"));
        assert_eq!(
            proposal.assessment_trigger.as_deref(),
            Some(trigger.as_str())
        );
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "root")
                .expect("original proposal")
                .task_status,
            Some(TaskStatus::Failed),
            "the failed original remains in the immutable history"
        );
        let task = release_campaign_task(&mut connection, proposal.id)
            .expect("release")
            .expect("corrective Task admitted");
        assert_eq!(task.acceptance, vec!["corrective is accepted".to_owned()]);
        let job = start_code_job(&mut connection, first.id, task.id, SHA, "namespace")
            .expect("corrective code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("corrective code job succeeded");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the corrected frontier must request a fresh assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("fresh assessment wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("fresh wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the corrective resolved the failed root",
        )
        .expect("satisfied assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "root")
                .expect("root")
                .task_status,
            Some(TaskStatus::Failed)
        );
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "corrective")
                .expect("corrective")
                .task_status,
            Some(TaskStatus::Checked)
        );
    }

    #[test]
    fn gaps_can_add_authorized_work_after_every_original_task_succeeded() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-remaining").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("root verification");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the Goal still needs remaining work",
        )
        .expect("gaps assessment");

        let remaining = proposal("remaining", repository.id, Vec::new());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[remaining])
            .expect("remaining Goal work");
        let remaining = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "remaining")
            .expect("remaining proposal");
        assert!(remaining.corrective);
        assert!(remaining.resolves.is_none());
        let task = release_campaign_task(&mut connection, remaining.id)
            .expect("release")
            .expect("remaining work admitted");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("remaining code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("remaining work failed"),
            false,
        )
        .expect("remaining failure");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the failed remaining frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the remaining Goal work failed",
        )
        .expect("replacement gaps assessment");

        let mut replacement = proposal("remaining-fix", repository.id, Vec::new());
        replacement.resolves = Some("remaining".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[replacement])
            .expect("remaining replacement");
        let replacement = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "remaining-fix")
            .expect("replacement proposal");
        let task = release_campaign_task(&mut connection, replacement.id)
            .expect("release")
            .expect("replacement admitted");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("replacement code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("replacement verification");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the completed frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("fresh wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the remaining Goal work is verified by its replacement",
        )
        .expect("satisfied assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "remaining")
                .expect("remaining")
                .task_status,
            Some(TaskStatus::Failed)
        );
    }

    #[test]
    fn a_cancelled_required_task_can_be_replaced_without_erasing_it() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-cancelled").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        super::cancel_task(&mut connection, root.id).expect("cancelled root");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("cancelled frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the cancelled Task leaves required work",
        )
        .expect("gaps assessment");
        let mut replacement = proposal("replacement", repository.id, Vec::new());
        replacement.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[replacement])
            .expect("cancellation replacement");
        let replacement = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "replacement")
            .expect("replacement proposal");
        let task = release_campaign_task(&mut connection, replacement.id)
            .expect("release")
            .expect("replacement admitted");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("replacement code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("replacement verification");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("replacement frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("fresh wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the verified replacement covers the cancelled work",
        )
        .expect("satisfied assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "root")
                .expect("root")
                .task_status,
            Some(TaskStatus::Cancelled)
        );
    }

    #[test]
    fn abandonment_cancels_released_work_and_blocks_release_and_assessment() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-abandon").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("child", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let child_id = campaign.proposals[1].id;
        let independent_repository =
            register_repository(&mut connection, "/tmp/usine-campaign-abandon-independent")
                .expect("independent repo");
        let independent = publish_campaign(
            &mut connection,
            &campaign_plan(
                independent_repository.id,
                vec![proposal(
                    "independent",
                    independent_repository.id,
                    Vec::new(),
                )],
            ),
        )
        .expect("independent campaign");
        let independent_root = release_campaign_task(&mut connection, independent.proposals[0].id)
            .expect("release")
            .expect("independent task");

        let abandoned = abandon_campaign(&mut connection, campaign.id).expect("abandoned campaign");
        assert_eq!(abandoned.status, CampaignStatus::Abandoned);
        assert_eq!(
            get_campaign(&connection, independent.id)
                .expect("independent campaign")
                .status,
            CampaignStatus::Published,
            "abandonment is scoped to the selected Campaign"
        );
        assert_eq!(
            get_task(&connection, independent_root.id)
                .expect("independent task")
                .status,
            TaskStatus::Admitted,
            "abandonment must not cancel unrelated Campaign work"
        );
        assert_eq!(
            get_task(&connection, root.id).expect("root").status,
            TaskStatus::Cancelled
        );
        assert!(!crate::reconcile::campaign_task_ready(&abandoned, child_id));
        assert!(
            release_campaign_task(&mut connection, child_id)
                .expect("release decision")
                .is_none(),
            "abandonment must not release dependent work"
        );
        assert!(matches!(
            crate::reconcile::decide_campaign(&abandoned),
            crate::reconcile::CampaignDecision::Idle
        ));
        let checkpoint = checkpoint_campaign(&mut connection, campaign.id)
            .expect_err("abandoned campaign cannot checkpoint")
            .to_string();
        assert!(checkpoint.contains("abandoned"), "{checkpoint}");
        let assessment = record_campaign_assessment(
            &mut connection,
            campaign.id,
            None,
            CampaignVerdict::Satisfied,
            "must not be recorded",
        )
        .expect_err("abandoned campaign cannot be assessed")
        .to_string();
        assert!(assessment.contains("abandoned"), "{assessment}");
        let proposal_error = propose_campaign_tasks(
            &mut connection,
            campaign.id,
            &[proposal("late", repository.id, Vec::new())],
        )
        .expect_err("abandoned campaign cannot admit corrective work")
        .to_string();
        assert!(proposal_error.contains("abandoned"), "{proposal_error}");
        assert_eq!(
            abandon_campaign(&mut connection, campaign.id)
                .expect("repeated abandonment")
                .status,
            CampaignStatus::Abandoned
        );
    }

    #[test]
    fn abandonment_cancels_pending_delivery_and_preserves_a_dispatched_merge() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository = register_repository(&mut connection, "/tmp/usine-campaign-abandon-merge")
            .expect("repo");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "acme".to_owned(),
                name: "widgets".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: Vec::new(),
                wake_command: None,
                merge_method: Default::default(),
            },
        )
        .expect("delivery settings");

        let first = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("pending", repository.id, Vec::new())],
            ),
        )
        .expect("pending campaign");
        let pending = release_campaign_task(&mut connection, first.proposals[0].id)
            .expect("release")
            .expect("pending task");
        let job = start_code_job(&mut connection, repository.id, pending.id, SHA, "namespace")
            .expect("pending code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("pending verification");
        abandon_campaign(&mut connection, first.id).expect("pending abandonment");
        assert_eq!(
            get_task(&connection, pending.id).expect("pending").status,
            TaskStatus::Cancelled
        );
        let refused = start_delivery_job(
            &mut connection,
            repository.id,
            pending.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(1),
        )
        .expect_err("cancelled pending delivery must not start")
        .to_string();
        assert!(refused.contains("cancelled"), "{refused}");

        let second = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("dispatched", repository.id, Vec::new())],
            ),
        )
        .expect("dispatched campaign");
        let dispatched = release_campaign_task(&mut connection, second.proposals[0].id)
            .expect("release")
            .expect("dispatched task");
        let job = start_code_job(
            &mut connection,
            repository.id,
            dispatched.id,
            SHA,
            "namespace",
        )
        .expect("dispatched code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("dispatched verification");
        let branch = get_task(&connection, dispatched.id)
            .expect("dispatched task")
            .branch
            .expect("dispatched branch");
        record_published_pull_request(
            &mut connection,
            dispatched.id,
            CANDIDATE,
            &PullRequestFact {
                number: 2,
                url: "https://github.com/acme/widgets/pull/2".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                merged: false,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("dispatched publication");
        let job = start_delivery_job(
            &mut connection,
            repository.id,
            dispatched.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(2),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, job.id).expect("merge dispatched");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                rusqlite::params![STALE, dispatched.id],
            )
            .expect("newer persisted candidate");
        assert_eq!(
            get_task(&connection, dispatched.id)
                .expect("dispatched")
                .candidate_sha
                .as_deref(),
            Some(STALE),
            "the newer candidate remains visible before abandonment"
        );
        abandon_campaign(&mut connection, second.id).expect("dispatched abandonment");
        let task = get_task(&connection, dispatched.id).expect("dispatched");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "an already dispatched merge cannot be withdrawn"
        );
        assert_eq!(
            task.candidate_sha.as_deref(),
            Some(CANDIDATE),
            "abandonment must keep the dispatched merge candidate observable"
        );
        assert!(
            super::delivery_merge_dispatched(&connection, dispatched.id)
                .expect("merge dispatch fact")
        );
        let snapshot = load_delivery_task(
            &connection,
            get_task(&connection, dispatched.id).expect("dispatched"),
        )
        .expect("delivery snapshot");
        assert!(snapshot.campaign_abandoned);
        assert_eq!(
            crate::reconcile::decide_delivery(
                snapshot.task.delivery.as_ref().expect("delivery settings"),
                &snapshot
            ),
            crate::reconcile::Decision::Idle,
            "an abandoned Campaign Task may only observe its merge outcome"
        );
        assert!(
            start_repair_code_job(
                &mut connection,
                repository.id,
                dispatched.id,
                &RepairFeedback {
                    review_id: 5,
                    reviewed_sha: CANDIDATE.to_owned(),
                    author: "compte-rendu".to_owned(),
                    body: "please change the dispatched work".to_owned(),
                    comments: Vec::new(),
                },
                "namespace",
            )
            .expect("repair decision")
            .is_none(),
            "a later changes-requested review must not start a repair"
        );
        for kind in [DeliveryJobKind::Publish, DeliveryJobKind::Merge] {
            let refused = start_delivery_job(
                &mut connection,
                repository.id,
                dispatched.id,
                kind,
                CANDIDATE,
                Some(2),
            )
            .expect_err("abandoned delivery work must not start")
            .to_string();
            assert!(refused.contains("abandoned campaign"), "{refused}");
        }
        assert_eq!(
            super::mark_task_merged(&mut connection, dispatched.id, None)
                .expect("merge observation")
                .status,
            TaskStatus::Merged
        );
    }

    #[test]
    fn abandonment_preserves_a_succeeded_merge_awaiting_task_settlement() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository = register_repository(
            &mut connection,
            "/tmp/usine-campaign-abandon-succeeded-merge",
        )
        .expect("repo");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "acme".to_owned(),
                name: "widgets".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: Vec::new(),
                wake_command: None,
                merge_method: Default::default(),
            },
        )
        .expect("delivery settings");

        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("succeeded", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let task = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("released task");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("verification");
        let branch = get_task(&connection, task.id)
            .expect("task")
            .branch
            .expect("branch");
        record_published_pull_request(
            &mut connection,
            task.id,
            CANDIDATE,
            &PullRequestFact {
                number: 2,
                url: "https://github.com/acme/widgets/pull/2".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                merged: false,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("publication");
        let merge = start_delivery_job(
            &mut connection,
            repository.id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(2),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, merge.id).expect("merge dispatched");
        finish_delivery_job(&mut connection, merge.id, CodeJobStatus::Succeeded, None)
            .expect("merge response recorded");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                rusqlite::params![STALE, task.id],
            )
            .expect("newer candidate");

        abandon_campaign(&mut connection, campaign.id).expect("abandonment");

        let task = get_task(&connection, task.id).expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "a persisted successful merge remains observable after abandonment"
        );
        assert!(task.delivery_pending);
        assert_eq!(
            task.candidate_sha.as_deref(),
            Some(CANDIDATE),
            "abandonment restores the dispatched merge candidate"
        );
        let merge = get_delivery_job(&connection, merge.id).expect("merge job");
        assert_eq!(merge.status, CodeJobStatus::Succeeded);
        assert!(
            merge.dispatched,
            "the successful response stays dispatched until its Task settles"
        );
        assert!(
            super::delivery_merge_dispatched(&connection, task.id).expect("merge dispatch fact")
        );
    }

    #[test]
    fn an_active_second_attempt_blocks_campaign_acceptance_at_checkpoint() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository = register_repository(&mut connection, "/tmp/usine-campaign-active-attempt")
            .expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("root failed"),
            false,
        )
        .expect("failed root");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "root failed",
        )
        .expect("gaps assessment");
        let mut first = proposal("first", repository.id, Vec::new());
        first.resolves = Some("root".to_owned());
        let mut second = proposal("second", repository.id, Vec::new());
        second.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[first, second])
            .expect("two attempts");
        let first = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "first")
            .expect("first attempt");
        let second = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "second")
            .expect("second attempt");
        let first_task = release_campaign_task(&mut connection, first.id)
            .expect("release")
            .expect("first admitted");
        let second_task = release_campaign_task(&mut connection, second.id)
            .expect("release")
            .expect("second admitted");
        let job = start_code_job(
            &mut connection,
            repository.id,
            first_task.id,
            SHA,
            "namespace",
        )
        .expect("first code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("first verified");
        assert_eq!(
            get_task(&connection, second_task.id)
                .expect("second task")
                .status,
            TaskStatus::Admitted
        );
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("campaign")
            ),
            "an active replacement attempt still requires execution"
        );
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("checkpoint must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("checkpoint wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the first attempt passed",
        )
        .expect("assessment recorded");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(
            campaign
                .assessment
                .as_ref()
                .is_some_and(|assessment| !assessment.accepted),
            "an admitted second attempt prevents acceptance"
        );
    }

    #[test]
    fn a_merged_correction_supplies_the_integrated_base_for_a_same_repository_dependent() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-merged-base").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("child", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("implementer failed"),
            false,
        )
        .expect("failed root");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "root failed",
        )
        .expect("gaps assessment");
        let mut reviewed = proposal("reviewed-fix", repository.id, Vec::new());
        reviewed.resolves = Some("root".to_owned());
        let mut merged = proposal("merged-fix", repository.id, Vec::new());
        merged.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[reviewed, merged])
            .expect("corrective attempts");
        let reviewed_id = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "reviewed-fix")
            .map(|proposal| proposal.id)
            .expect("reviewed correction");
        let merged_id = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "merged-fix")
            .map(|proposal| proposal.id)
            .expect("merged correction");
        let child_id = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "child")
            .map(|proposal| proposal.id)
            .expect("child");
        let reviewed_task = release_campaign_task(&mut connection, reviewed_id)
            .expect("release")
            .expect("reviewed correction released");
        let merged_task = release_campaign_task(&mut connection, merged_id)
            .expect("release")
            .expect("merged correction released");
        for (task_id, candidate) in [(reviewed_task.id, REPAIRED), (merged_task.id, CANDIDATE)] {
            let job = start_code_job(&mut connection, repository.id, task_id, SHA, "namespace")
                .expect("code job");
            finish_code_job(
                &mut connection,
                job.id,
                CodeJobStatus::Succeeded,
                Some(candidate),
                &[],
                None,
                false,
            )
            .expect("verified correction");
        }
        connection
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![TaskStatus::ReviewedPr.as_str(), reviewed_task.id],
            )
            .expect("reviewed correction status");
        connection
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![TaskStatus::Merged.as_str(), merged_task.id],
            )
            .expect("merged correction status");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(crate::reconcile::campaign_task_ready(&campaign, child_id));
        let release = super::campaign_release(&connection, child_id)
            .expect("release facts")
            .expect("child ready");
        assert_eq!(
            release.same_repository_integrations,
            vec![CANDIDATE.to_owned()],
            "the earlier reviewed_pr attempt must not shadow the merged correction"
        );
        let child = super::release_campaign_task_at(&mut connection, child_id, Some(CANDIDATE))
            .expect("release child")
            .expect("child released");
        assert_eq!(child.status, TaskStatus::Admitted);
        assert_eq!(child.base_sha, CANDIDATE);
    }

    #[test]
    fn a_recorded_human_merge_after_reviewed_pr_releases_a_same_repository_dependent() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-reviewed-release")
                .expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("after", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release root")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        connection
            .execute(
                "UPDATE tasks SET delivery_pending = 1 WHERE id = ?1",
                [root.id],
            )
            .expect("pending delivery");
        super::mark_task_reviewed_pr(&mut connection, root.id).expect("reviewed PR");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(!crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[1].id
        ));

        super::record_pull_request(
            &mut connection,
            root.id,
            &PullRequestFact {
                number: 10,
                url: "https://example.invalid/pull/10".to_owned(),
                state: "closed".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: "usine/test/task-1".to_owned(),
                base_branch: "main".to_owned(),
                merged: true,
                merge_commit_sha: Some(REPAIRED.to_owned()),

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("human merge observation");
        super::mark_task_merged(&mut connection, root.id, Some(REPAIRED))
            .expect("merged after reviewed PR");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.proposals[0].task_status, Some(TaskStatus::Merged));
        let release = super::campaign_release(&connection, campaign.proposals[1].id)
            .expect("release facts")
            .expect("dependent is ready");
        assert_eq!(release.same_repository_integrations, vec![REPAIRED]);
        let child = super::release_campaign_task_at(
            &mut connection,
            campaign.proposals[1].id,
            Some(REPAIRED),
        )
        .expect("release dependent")
        .expect("dependent released");
        assert_eq!(child.status, TaskStatus::Admitted);
        assert_eq!(child.base_sha, REPAIRED);
    }
}
