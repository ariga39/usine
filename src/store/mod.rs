//! Durable SQLite facts split by the domain that owns them.
//!
//! The `schema` module owns the database file and its versioned migration gate. Every
//! other module records or reads facts for one product domain and keeps its
//! inline tests with that domain. Items remain re-exported here so callers and
//! integration tests keep addressing them as `store::<item>`.

mod campaign;
mod codejob;
mod delivery;
mod repository;
mod review;
mod schema;
mod task;

#[cfg(test)]
pub(crate) mod test_support;

pub use campaign::*;
pub use codejob::*;
pub use delivery::*;
pub use repository::*;
pub use review::*;
pub use schema::*;
pub use task::*;

pub(crate) use crate::error::{Error, Result};
pub(crate) use campaign::{release_campaign_task_at, validate_new_campaign};
pub(crate) use delivery::record_pull_request_in;
pub(crate) use repository::validate_text;
pub(crate) use review::{load_delivery_task, truncate_text};
pub(crate) use task::{
    admit_task_contract_in, normalize_acceptance, normalize_acceptance_checks, validate_exact_sha,
};

use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const ABANDONED: &str = "abandoned";
pub(crate) const ACCEPTED: &str = "accepted";
pub(crate) const ADMITTED: &str = "admitted";
pub(crate) const AWAITING_DECISION: &str = "awaiting_decision";
pub(crate) const CANCELLED: &str = "cancelled";
pub(crate) const GAPS: &str = "gaps";
pub(crate) const INCONCLUSIVE: &str = "inconclusive";
pub(crate) const PUBLISHED: &str = "published";
pub(crate) const SATISFIED: &str = "satisfied";
pub(crate) const CHECKED: &str = "checked";
pub(crate) const FAILED: &str = "failed";
pub(crate) const REVIEWED_PR: &str = "reviewed_pr";
pub(crate) const MERGED: &str = "merged";
pub(crate) const RUNNING: &str = "running";
pub(crate) const SUCCEEDED: &str = "succeeded";
pub(crate) const INTERRUPTED: &str = "interrupted";
pub(crate) const PUBLISH: &str = "publish";
pub(crate) const MERGE: &str = "merge";
pub(crate) const BASE_SHA_LENGTH: usize = 40;
pub(crate) const TASK_BRANCH_PREFIX: &str = "usine";
pub(crate) const MAX_REPAIR_COMMENTS: usize = 50;
pub(crate) const MAX_REPAIR_COMMENT_LENGTH: usize = 4096;
pub(crate) const MAX_REPAIR_FEEDBACK_LENGTH: usize = 32 * 1024;
pub(crate) const MAX_CAMPAIGN_ASSESSMENT_SUMMARY: usize = 32 * 1024;
pub(crate) const MAX_NOTIFY_CHECK_OUTPUT: usize = 4096;
pub(crate) const MAX_NOTIFY_LOCAL_CHECKS: usize = 50;

pub(crate) fn now_ms() -> Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::internal(format!("system clock is before the epoch: {error}")))?;
    i64::try_from(elapsed.as_millis())
        .map_err(|_| Error::internal("system clock is too far in the future"))
}
