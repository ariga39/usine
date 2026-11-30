//! Repository registration, configuration, and GitHub delivery settings.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Debug, Serialize)]
pub struct Repository {
    pub id: i64,
    pub common_dir: String,
}

/// GitHub delivery settings used by future publication and merge jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverySettings {
    pub owner: String,
    pub name: String,
    pub base_branch: String,
    pub trusted_reviewers: Vec<String>,
    pub checks: Vec<String>,
    /// Host command that wakes the responsible AI orchestrator for a
    /// `COMMENTED`-only review. The bounded payload is written to its stdin.
    #[serde(default)]
    pub wake_command: Option<String>,
}

impl DeliverySettings {
    pub fn validate(&self) -> Result<()> {
        validate_text("owner", &self.owner)?;
        validate_text("name", &self.name)?;
        validate_text("base_branch", &self.base_branch)?;
        for reviewer in &self.trusted_reviewers {
            validate_text("trusted_reviewers", reviewer)?;
        }
        for check in &self.checks {
            validate_text("checks", check)?;
        }
        if let Some(command) = &self.wake_command {
            validate_text("wake_command", command)?;
        }
        Ok(())
    }
}

/// One repository-owned command that must pass before acceptance checks run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCheck {
    pub command: String,
    pub timeout_ms: u64,
}

/// One additional repository-owned command run against the frozen candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCheck {
    pub id: String,
    pub command: String,
    pub timeout_ms: u64,
}

/// Sandbox and check settings used by future `CodeJob`s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryConfiguration {
    pub image: String,
    pub max_duration_seconds: u64,
    pub project_check: ProjectCheck,
    pub acceptance_checks: Vec<AcceptanceCheck>,
}

impl RepositoryConfiguration {
    pub fn validate(&self) -> Result<()> {
        validate_text("image", &self.image)?;
        if self.max_duration_seconds == 0 {
            return Err(Error::invalid("max_duration_seconds must be positive"));
        }
        validate_check(
            "project_check",
            &self.project_check.command,
            self.project_check.timeout_ms,
        )?;
        for check in &self.acceptance_checks {
            validate_text("acceptance_checks id", &check.id)?;
            validate_check(
                "acceptance_checks command",
                &check.command,
                check.timeout_ms,
            )?;
        }
        Ok(())
    }
}

/// Reject an empty value without restricting the operator's command text.
pub(crate) fn validate_text(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::invalid(format!("{field} must not be blank")));
    }
    Ok(())
}

fn validate_check(field: &str, command: &str, timeout_ms: u64) -> Result<()> {
    validate_text(field, command)?;
    if timeout_ms == 0 {
        return Err(Error::invalid(format!(
            "{field} timeout_ms must be positive"
        )));
    }
    Ok(())
}

/// Register a canonical common Git directory and return its durable identity.
pub fn register_repository(connection: &mut Connection, common_dir: &str) -> Result<Repository> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT INTO repositories (common_dir) VALUES (?1) \
         ON CONFLICT(common_dir) DO NOTHING",
        [common_dir],
    )?;
    let repository = transaction.query_row(
        "SELECT id, common_dir FROM repositories WHERE common_dir = ?1",
        [common_dir],
        repository_row,
    )?;
    transaction.commit()?;
    Ok(repository)
}

pub fn get_repository(connection: &Connection, id: i64) -> Result<Repository> {
    connection
        .query_row(
            "SELECT id, common_dir FROM repositories WHERE id = ?1",
            [id],
            repository_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("repository {id} does not exist")))
}

/// Return whether this state directory still owns an uncleaned VM.
pub fn repository_cleanup_pending(connection: &Connection, repository_id: i64) -> Result<bool> {
    let pending: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM code_jobs \
         WHERE repository_id = ?1 AND cleanup_pending = 1)",
        [repository_id],
        |row| row.get(0),
    )?;
    Ok(pending != 0)
}

fn repository_row(row: &Row<'_>) -> rusqlite::Result<Repository> {
    Ok(Repository {
        id: row.get(0)?,
        common_dir: row.get(1)?,
    })
}

/// Read the sandbox and check settings for one repository, if configured.
pub fn get_repository_configuration(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<RepositoryConfiguration>> {
    get_repository(connection, repository_id)?;
    let stored = connection
        .query_row(
            "SELECT image, max_duration_seconds, project_check, acceptance_checks \
             FROM repository_configurations WHERE repository_id = ?1",
            [repository_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((image, max_duration_seconds, project_check, acceptance_checks)) = stored else {
        return Ok(None);
    };
    Ok(Some(RepositoryConfiguration {
        image,
        max_duration_seconds: u64::try_from(max_duration_seconds).map_err(|_| {
            Error::internal("stored max_duration_seconds is not a positive integer")
        })?,
        project_check: serde_json::from_str(&project_check)?,
        acceptance_checks: serde_json::from_str(&acceptance_checks)?,
    }))
}

/// Replace the sandbox and check settings used by future jobs.
pub fn set_repository_configuration(
    connection: &mut Connection,
    repository_id: i64,
    configuration: &RepositoryConfiguration,
) -> Result<RepositoryConfiguration> {
    configuration.validate()?;
    let project_check = serde_json::to_string(&configuration.project_check)?;
    let acceptance_checks = serde_json::to_string(&configuration.acceptance_checks)?;
    let max_duration_seconds = i64::try_from(configuration.max_duration_seconds)
        .map_err(|_| Error::invalid("max_duration_seconds is too large"))?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "INSERT INTO repository_configurations \
             (repository_id, image, max_duration_seconds, project_check, acceptance_checks) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(repository_id) DO UPDATE SET \
             image = excluded.image, \
             max_duration_seconds = excluded.max_duration_seconds, \
             project_check = excluded.project_check, \
             acceptance_checks = excluded.acceptance_checks",
        params![
            repository_id,
            configuration.image,
            max_duration_seconds,
            project_check,
            acceptance_checks
        ],
    )?;
    transaction.commit()?;
    Ok(configuration.clone())
}

/// Read the GitHub delivery settings for one repository, if configured.
pub fn get_delivery_settings(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<DeliverySettings>> {
    get_repository(connection, repository_id)?;
    let stored = connection
        .query_row(
            "SELECT owner, name, base_branch, trusted_reviewers, checks, wake_command \
             FROM repository_delivery WHERE repository_id = ?1",
            [repository_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((owner, name, base_branch, trusted_reviewers, checks, wake_command)) = stored else {
        return Ok(None);
    };
    Ok(Some(DeliverySettings {
        owner,
        name,
        base_branch,
        trusted_reviewers: serde_json::from_str(&trusted_reviewers)?,
        checks: serde_json::from_str(&checks)?,
        wake_command,
    }))
}

/// Replace the GitHub delivery settings used by future jobs.
pub fn set_delivery_settings(
    connection: &mut Connection,
    repository_id: i64,
    settings: &DeliverySettings,
) -> Result<DeliverySettings> {
    settings.validate()?;
    let trusted_reviewers = serde_json::to_string(&settings.trusted_reviewers)?;
    let checks = serde_json::to_string(&settings.checks)?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "INSERT INTO repository_delivery \
             (repository_id, owner, name, base_branch, trusted_reviewers, checks, wake_command) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(repository_id) DO UPDATE SET \
             owner = excluded.owner, \
             name = excluded.name, \
             base_branch = excluded.base_branch, \
             trusted_reviewers = excluded.trusted_reviewers, \
             checks = excluded.checks, \
             wake_command = excluded.wake_command",
        params![
            repository_id,
            settings.owner,
            settings.name,
            settings.base_branch,
            trusted_reviewers,
            checks,
            settings.wake_command
        ],
    )?;
    transaction.commit()?;
    Ok(settings.clone())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use tempfile::TempDir;

    use crate::store::*;
    #[test]
    fn rejects_blank_delivery_coordinates() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        let error = set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: " ".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: Vec::new(),
                checks: Vec::new(),
                wake_command: None,
            },
        )
        .expect_err("blank owner");
        assert!(matches!(error, crate::error::Error::Invalid(_)));
    }
}
