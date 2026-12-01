use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::codejob::Engine;
use crate::delivery::{github_remote_url, github_token};
use crate::error::{Error, Result};
use crate::git;
use crate::remote;
use crate::store::{
    self, AcceptanceCheck, Campaign, CampaignRelease, CampaignVerdict, NewCampaign,
    NewCampaignTask, Task, TaskAuthorization,
};

/// One immutable Campaign publication received from the local API.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationRequest {
    pub repository_id: i64,
    #[serde(default)]
    pub anchor_sha: Option<String>,
    pub goal: String,
    #[serde(default)]
    pub proposals: Vec<ProposalRequest>,
}

/// One Task proposal with its repository, optional base commit, and dependencies.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalRequest {
    pub key: String,
    pub repository_id: i64,
    #[serde(default)]
    pub base_sha: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub acceptance_checks: Vec<AcceptanceCheck>,
    #[serde(default)]
    pub merge: bool,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Original failed proposal key that this corrective Task resolves.
    #[serde(default)]
    pub resolves: Option<String>,
}

impl ProposalRequest {
    fn into_new_task(self, base_sha: String) -> NewCampaignTask {
        NewCampaignTask {
            key: self.key,
            repository_id: self.repository_id,
            base_sha,
            title: self.title,
            instructions: self.instructions,
            acceptance: self.acceptance,
            acceptance_checks: self.acceptance_checks,
            authorization: TaskAuthorization { merge: self.merge },
            dependencies: self.depends_on,
            resolves: self.resolves,
        }
    }
}

impl PublicationRequest {
    fn into_campaign(self, anchor_sha: String) -> NewCampaign {
        NewCampaign {
            repository_id: self.repository_id,
            anchor_sha,
            goal: self.goal,
            proposals: self
                .proposals
                .into_iter()
                .map(|proposal| {
                    let base_sha = proposal.base_sha.clone().unwrap_or_default();
                    proposal.into_new_task(base_sha)
                })
                .collect(),
        }
    }
}

/// Verify every host commit and publish one immutable Goal with its proposals.
///
/// An omitted anchor or proposal base resolves the current remote target and
/// persists that exact SHA. Every supplied SHA must name an exact commit in the
/// repository that owns it. Git verification happens before the publication
/// transaction, so an unverifiable input leaves no Campaign row behind.
pub async fn publish(
    engine: &Engine,
    request: PublicationRequest,
    shutdown: &CancellationToken,
) -> Result<Campaign> {
    let anchor_sha = match request.anchor_sha.as_deref() {
        Some(sha) => sha.to_owned(),
        None => {
            remote::resolve_target(
                engine,
                request.repository_id,
                "campaign anchor_sha",
                shutdown,
            )
            .await?
        }
    };
    let mut campaign = request.into_campaign(anchor_sha);

    let anchor_repository =
        engine.with(|connection| store::get_repository(connection, campaign.repository_id))?;
    if !git::is_commit(&anchor_repository.common_dir, &campaign.anchor_sha).await? {
        return Err(Error::invalid(format!(
            "anchor_sha {} does not name a commit in repository {}",
            campaign.anchor_sha, campaign.repository_id
        )));
    }
    for proposal in &mut campaign.proposals {
        let base_sha = match proposal.base_sha.is_empty() {
            true => {
                remote::resolve_target(
                    engine,
                    proposal.repository_id,
                    &format!("proposal {} base_sha", proposal.key),
                    shutdown,
                )
                .await?
            }
            false => proposal.base_sha.clone(),
        };
        let repository =
            engine.with(|connection| store::get_repository(connection, proposal.repository_id))?;
        if !git::is_commit(&repository.common_dir, &base_sha).await? {
            return Err(Error::invalid(format!(
                "proposal {} base_sha {} does not name a commit in repository {}",
                proposal.key, base_sha, proposal.repository_id
            )));
        }
        proposal.base_sha = base_sha;
    }
    store::validate_new_campaign(&campaign)?;

    engine.with(|connection| store::publish_campaign(connection, &campaign))
}

/// Append corrective Task proposals after verifying their exact host commits.
///
/// Scope and authority are checked inside the same SQLite transaction that
/// appends the proposals, so an unverified base or an out-of-scope repository
/// leaves the immutable Goal unchanged.
pub async fn propose(
    engine: &Engine,
    campaign_id: i64,
    proposals: Vec<ProposalRequest>,
    shutdown: &CancellationToken,
) -> Result<Campaign> {
    if proposals.is_empty() {
        return Err(Error::invalid(
            "corrective proposals must contain at least one proposal",
        ));
    }
    let mut proposals = proposals;
    for request in &mut proposals {
        let base_sha = match request.base_sha.as_deref() {
            Some(sha) => sha.to_owned(),
            None => {
                remote::resolve_target(
                    engine,
                    request.repository_id,
                    &format!("proposal {} base_sha", request.key),
                    shutdown,
                )
                .await?
            }
        };
        let repository =
            engine.with(|connection| store::get_repository(connection, request.repository_id))?;
        if !git::is_commit(&repository.common_dir, &base_sha).await? {
            return Err(Error::invalid(format!(
                "proposal {} base_sha {} does not name a commit in repository {}",
                request.key, base_sha, request.repository_id
            )));
        }
        request.base_sha = Some(base_sha);
    }
    let proposals = proposals
        .into_iter()
        .map(|request| {
            let base_sha = request.base_sha.clone().unwrap_or_default();
            request.into_new_task(base_sha)
        })
        .collect::<Vec<_>>();
    engine.with(|connection| store::propose_campaign_tasks(connection, campaign_id, &proposals))
}

/// Record one explicit assessment checkpoint at the current frontier.
pub fn checkpoint(engine: &Engine, campaign_id: i64) -> Result<Campaign> {
    engine.with(|connection| store::checkpoint_campaign(connection, campaign_id))
}

/// Record the responsible orchestrator's verdict for one confirmed wakeup.
pub fn assess(
    engine: &Engine,
    campaign_id: i64,
    trigger: Option<&str>,
    verdict: CampaignVerdict,
    summary: &str,
) -> Result<Campaign> {
    engine.with(|connection| {
        store::record_campaign_assessment(connection, campaign_id, trigger, verdict, summary)
    })
}

/// Release one ready Campaign proposal.
///
/// A proposal with same-repository predecessors resolves the authorized remote
/// branch into a private host ref, verifies every predecessor's exact integrated
/// commit (the pull request merge commit, possibly a squash or rebase commit)
/// is contained in that exact base, and admits the Task from it. The immutable
/// proposal keeps its publication base and authority.
pub async fn release(
    engine: &Engine,
    campaign_task_id: i64,
    shutdown: &CancellationToken,
) -> Result<Option<Task>> {
    let Some(release) =
        engine.with(|connection| store::campaign_release(connection, campaign_task_id))?
    else {
        return Ok(None);
    };
    if release.same_repository_integrations.is_empty() {
        return engine
            .with(|connection| store::release_campaign_task(connection, campaign_task_id));
    }
    let settings = release.delivery.as_ref().ok_or_else(|| {
        Error::unavailable(format!(
            "campaign task {} follows same-repository predecessors but repository {} \
             has no authorized delivery branch",
            release.key, release.repository_id
        ))
    })?;
    let remote_url = github_remote_url(settings);
    release_integrated(
        engine,
        release,
        &remote_url,
        github_token().as_deref(),
        shutdown,
    )
    .await
}

/// Fetch and verify the integrated base behind one resolved release.
async fn release_integrated(
    engine: &Engine,
    release: CampaignRelease,
    remote_url: &str,
    token: Option<&str>,
    shutdown: &CancellationToken,
) -> Result<Option<Task>> {
    let settings = release.delivery.as_ref().ok_or_else(|| {
        Error::unavailable(format!(
            "campaign task {} has no authorized delivery branch",
            release.key
        ))
    })?;
    let repository =
        engine.with(|connection| store::get_repository(connection, release.repository_id))?;
    let destination = campaign_base_ref(engine.namespace(), release.campaign_task_id);
    let fetched = git::fetch_branch(
        &repository.common_dir,
        remote_url,
        &settings.base_branch,
        &destination,
        token,
        shutdown,
        shutdown,
    )
    .await?;
    if fetched.is_none() {
        return Ok(None);
    }
    let integrated = git::rev_parse(&repository.common_dir, &destination).await?;
    if !git::is_commit(&repository.common_dir, &integrated).await? {
        return Err(Error::invalid(format!(
            "authorized branch {} for campaign task {} did not resolve to a commit",
            settings.base_branch, release.key
        )));
    }
    match git::is_ancestor(
        &repository.common_dir,
        &release.base_sha,
        &integrated,
        shutdown,
        shutdown,
    )
    .await?
    {
        Some(true) => {}
        Some(false) => {
            return Err(Error::invalid(format!(
                "authorized base {integrated} for campaign task {} does not contain the \
                 immutable proposal base {}",
                release.key, release.base_sha
            )));
        }
        None => return Ok(None),
    }
    for integrated_commit in &release.same_repository_integrations {
        match git::is_ancestor(
            &repository.common_dir,
            integrated_commit,
            &integrated,
            shutdown,
            shutdown,
        )
        .await?
        {
            Some(true) => {}
            Some(false) => {
                return Err(Error::invalid(format!(
                    "authorized base {integrated} for campaign task {} does not contain \
                     integrated predecessor {integrated_commit}",
                    release.key
                )));
            }
            None => return Ok(None),
        }
    }
    engine.with(|connection| {
        store::release_campaign_task_at(connection, release.campaign_task_id, Some(&integrated))
    })
}

fn campaign_base_ref(namespace: &str, campaign_task_id: i64) -> String {
    format!("refs/usine/{namespace}/campaigns/{campaign_task_id}/base")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use serde_json::json;

    use super::ProposalRequest;

    fn proposal_request(value: serde_json::Value) -> Result<ProposalRequest, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn proposal_accepts_canonical_dependency_and_resolution_fields() {
        let proposal = proposal_request(json!({
            "key": "corrective",
            "repository_id": 1,
            "base_sha": "0123456789abcdef0123456789abcdef01234567",
            "depends_on": ["root"],
            "resolves": "root",
        }))
        .expect("canonical proposal fields");
        assert_eq!(proposal.depends_on, ["root"]);
        assert_eq!(proposal.resolves.as_deref(), Some("root"));
    }

    #[test]
    fn proposal_rejects_undocumented_aliases() {
        for (field, value) in [
            ("dependencies", json!(["root"])),
            ("replaces", json!("root")),
            ("resolves_key", json!("root")),
            ("corrects", json!("root")),
        ] {
            let mut request = json!({
                "key": "corrective",
                "repository_id": 1,
                "base_sha": "0123456789abcdef0123456789abcdef01234567",
            });
            request
                .as_object_mut()
                .expect("object")
                .insert(field.to_owned(), value);
            assert!(
                proposal_request(request).is_err(),
                "{field} must not be an accepted alias"
            );
        }
    }
}
