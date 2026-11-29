#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod activation;
pub mod checks;
pub mod delivery;
pub mod environment;
pub mod error;
pub mod forge;
pub mod git;
pub mod model;
pub mod serve;
pub mod store;
pub mod terminal;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

pub use error::{Error, Result};
pub use model::{
    ActivationRecord, CheckResult, DeliveryDecisionRecord, DeliveryRecord, DeliveryReviewRecord,
    LauncherConfig, RepositoryChecksInput, RepositoryChecksRecord, RepositoryDeliveryInput,
    RepositoryDeliveryRecord, RepositoryRecord, RepositoryRegistration, ReviewCommentEvidence,
    ReviewFeedback, TaskAuthorization, TaskContract, TaskRecord, TrustedReviewer,
};
pub use store::Store;

/// The Rust state database.
pub const DATABASE_FILE_NAME: &str = "usine-rust.sqlite";

/// The database owned by the retired TypeScript runtime.
pub const LEGACY_DATABASE_FILE_NAME: &str = "usine.sqlite";

/// Resolve the state directory from the CLI flag, environment, or user defaults.
pub fn state_directory(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return absolute(path);
    }
    if let Some(path) = non_empty_env("USINE_STATE_DIR") {
        return absolute(PathBuf::from(path));
    }
    let base = non_empty_env("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            non_empty_env("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        })
        .ok_or_else(|| {
            Error::Validation(
                "could not determine a state directory; set USINE_STATE_DIR or pass --state-dir"
                    .to_owned(),
            )
        })?;
    absolute(base.join("usine"))
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

fn non_empty_env(key: &str) -> Option<OsString> {
    env::var_os(key).filter(|value| !value.is_empty())
}
