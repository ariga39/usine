use serde::Deserialize;

use crate::codejob::Engine;
use crate::error::{Error, Result};
use crate::git;
use crate::store::{self, Campaign, NewCampaign, NewCampaignTask, TaskAuthorization};

/// One immutable Campaign publication received from the local API.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationRequest {
    pub repository_id: i64,
    pub anchor_sha: String,
    pub goal: String,
    #[serde(default)]
    pub proposals: Vec<ProposalRequest>,
}

/// One Task proposal with its repository, exact base commit, and dependencies.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalRequest {
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub merge: bool,
    #[serde(default, alias = "dependencies")]
    pub depends_on: Vec<String>,
}

impl PublicationRequest {
    fn into_campaign(self) -> NewCampaign {
        NewCampaign {
            repository_id: self.repository_id,
            anchor_sha: self.anchor_sha,
            goal: self.goal,
            proposals: self
                .proposals
                .into_iter()
                .map(|proposal| NewCampaignTask {
                    key: proposal.key,
                    repository_id: proposal.repository_id,
                    base_sha: proposal.base_sha,
                    acceptance: proposal.acceptance,
                    authorization: TaskAuthorization {
                        merge: proposal.merge,
                    },
                    dependencies: proposal.depends_on,
                })
                .collect(),
        }
    }
}

/// Verify every host commit and publish one immutable Goal with its proposals.
///
/// The anchor and every proposal base SHA must name an exact commit in the
/// repository that owns them. Git verification happens before the publication
/// transaction, so an unverifiable anchor leaves no Campaign row behind.
pub async fn publish(engine: &Engine, request: PublicationRequest) -> Result<Campaign> {
    let campaign = request.into_campaign();
    store::validate_new_campaign(&campaign)?;

    let anchor_repository =
        engine.with(|connection| store::get_repository(connection, campaign.repository_id))?;
    if !git::is_commit(&anchor_repository.common_dir, &campaign.anchor_sha).await? {
        return Err(Error::invalid(format!(
            "anchor_sha {} does not name a commit in repository {}",
            campaign.anchor_sha, campaign.repository_id
        )));
    }
    for proposal in &campaign.proposals {
        let repository =
            engine.with(|connection| store::get_repository(connection, proposal.repository_id))?;
        if !git::is_commit(&repository.common_dir, &proposal.base_sha).await? {
            return Err(Error::invalid(format!(
                "proposal {} base_sha {} does not name a commit in repository {}",
                proposal.key, proposal.base_sha, proposal.repository_id
            )));
        }
    }

    engine.with(|connection| store::publish_campaign(connection, &campaign))
}
