//! Unified repository registration, settings, and GitHub delivery defaults.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Deserializer, Serialize};

use super::*;

const DEFAULT_PROJECT_CHECK_TIMEOUT_MS: u64 = 900_000;
pub(crate) const DEFAULT_MAX_DURATION_SECONDS: u64 = 3600;

/// Configured integration method for a verified pull request.
///
/// The selected method is sent to GitHub when Usine merges; the pull request's
/// merge commit records the actual integrated result for dependency release.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMethod {
    #[default]
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "merge" => Ok(Self::Merge),
            "squash" => Ok(Self::Squash),
            "rebase" => Ok(Self::Rebase),
            other => Err(Error::internal(format!(
                "unsupported merge method {other} in the database"
            ))),
        }
    }
}

/// One registered repository with every repository-owned setting.
#[derive(Debug, Clone, Serialize)]
pub struct Repository {
    pub id: i64,
    pub common_dir: String,
    pub image: Option<String>,
    pub max_duration_seconds: Option<u64>,
    pub project_check: Option<ProjectCheck>,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub implementer_command: Option<String>,
    pub implementer_args: Option<Vec<String>>,
    pub owner: Option<String>,
    pub name: Option<String>,
    pub base_branch: Option<String>,
    pub merge_method: Option<MergeMethod>,
    pub trusted_reviewers: Option<Vec<String>>,
    pub checks: Option<Vec<String>>,
    pub wake_command: Option<String>,
    /// Nested view of the sandbox defaults for callers that group settings.
    pub configuration: Option<RepositoryConfiguration>,
    /// Nested view of the GitHub delivery defaults for callers that group settings.
    pub delivery: Option<DeliverySettings>,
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
    #[serde(default)]
    pub merge_method: MergeMethod,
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
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// One additional task-owned command run against the frozen candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCheck {
    pub id: String,
    pub command: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_PROJECT_CHECK_TIMEOUT_MS
}

impl AcceptanceCheck {
    pub fn validate(&self) -> Result<()> {
        validate_text("acceptance_checks id", &self.id)?;
        validate_check("acceptance_checks command", &self.command, self.timeout_ms)
    }
}

/// Sandbox and project-check settings used by future `CodeJob`s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryConfiguration {
    pub image: String,
    pub max_duration_seconds: u64,
    pub project_check: ProjectCheck,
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
        Ok(())
    }
}

/// A partial repository-settings update.
///
/// Missing fields keep their current value. Optional settings accept an explicit
/// JSON `null` to clear them.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryUpdate {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub image: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub max_duration_seconds: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub project_check: Option<Option<ProjectCheckUpdate>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub author_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub author_email: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub implementer_command: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub implementer_args: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub owner: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub base_branch: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub merge_method: Option<Option<MergeMethod>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub trusted_reviewers: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub checks: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub wake_command: Option<Option<String>>,
}

/// A partial project-check update that preserves an omitted timeout.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCheckUpdate {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn deserialize_nullable<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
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
        "INSERT INTO repositories (common_dir, max_duration_seconds) VALUES (?1, ?2) \
         ON CONFLICT(common_dir) DO NOTHING",
        params![common_dir, DEFAULT_MAX_DURATION_SECONDS as i64],
    )?;
    let repository = transaction.query_row(
        &format!("SELECT {REPOSITORY_COLUMNS} FROM repositories WHERE common_dir = ?1"),
        [common_dir],
        repository_row,
    )?;
    transaction.commit()?;
    Ok(repository)
}

pub fn get_repository(connection: &Connection, id: i64) -> Result<Repository> {
    connection
        .query_row(
            &format!("SELECT {REPOSITORY_COLUMNS} FROM repositories WHERE id = ?1"),
            [id],
            repository_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("repository {id} does not exist")))
}

/// List every registered repository with its complete effective settings.
pub fn list_repositories(connection: &Connection) -> Result<Vec<Repository>> {
    let mut statement = connection.prepare(&format!(
        "SELECT {REPOSITORY_COLUMNS} FROM repositories ORDER BY id"
    ))?;
    let repositories = statement
        .query_map([], repository_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(repositories)
}

const REPOSITORY_COLUMNS: &str = "id, common_dir, image, max_duration_seconds, project_check, \
     author_name, author_email, implementer_command, implementer_args, \
     owner, name, base_branch, merge_method, trusted_reviewers, checks, wake_command";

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
    let project_check = row.get::<_, Option<String>>(4)?;
    let implementer_args = row.get::<_, Option<String>>(8)?;
    let merge_method = row.get::<_, Option<String>>(12)?;
    let trusted_reviewers = row.get::<_, Option<String>>(13)?;
    let checks = row.get::<_, Option<String>>(14)?;
    let max_duration_seconds = row.get::<_, Option<i64>>(3)?;
    let mut repository = Repository {
        id: row.get(0)?,
        common_dir: row.get(1)?,
        image: row.get(2)?,
        max_duration_seconds: max_duration_seconds
            .map(|value| {
                u64::try_from(value).map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Integer,
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "stored max_duration_seconds is negative",
                        )),
                    )
                })
            })
            .transpose()?,
        project_check: project_check
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        author_name: row.get(5)?,
        author_email: row.get(6)?,
        implementer_command: row.get(7)?,
        implementer_args: implementer_args
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        owner: row.get(9)?,
        name: row.get(10)?,
        base_branch: row.get(11)?,
        merge_method: merge_method
            .map(|value| MergeMethod::parse(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    12,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        trusted_reviewers: trusted_reviewers
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    13,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        checks: checks
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    14,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        wake_command: row.get(15)?,
        configuration: None,
        delivery: None,
    };
    repository.configuration = match (
        repository.image.clone(),
        repository.max_duration_seconds,
        repository.project_check.clone(),
    ) {
        (Some(image), Some(max_duration_seconds), Some(project_check)) => {
            Some(RepositoryConfiguration {
                image,
                max_duration_seconds,
                project_check,
            })
        }
        _ => None,
    };
    repository.delivery = match (
        repository.owner.clone(),
        repository.name.clone(),
        repository.base_branch.clone(),
    ) {
        (Some(owner), Some(name), Some(base_branch)) => Some(DeliverySettings {
            owner,
            name,
            base_branch,
            trusted_reviewers: repository.trusted_reviewers.clone().unwrap_or_default(),
            checks: repository.checks.clone().unwrap_or_default(),
            wake_command: repository.wake_command.clone(),
            merge_method: repository.merge_method.unwrap_or_default(),
        }),
        _ => None,
    };
    Ok(repository)
}

/// Read the sandbox and project-check settings for one repository, if configured.
pub fn get_repository_configuration(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<RepositoryConfiguration>> {
    let repository = get_repository(connection, repository_id)?;
    let (Some(image), Some(max_duration_seconds), Some(project_check)) = (
        repository.image.clone(),
        repository.max_duration_seconds,
        repository.project_check.clone(),
    ) else {
        return Ok(None);
    };
    Ok(Some(RepositoryConfiguration {
        image,
        max_duration_seconds,
        project_check,
    }))
}

/// Replace the sandbox and project-check settings used by future jobs.
pub fn set_repository_configuration(
    connection: &mut Connection,
    repository_id: i64,
    configuration: &RepositoryConfiguration,
) -> Result<RepositoryConfiguration> {
    configuration.validate()?;
    let project_check = serde_json::to_string(&configuration.project_check)?;
    let max_duration_seconds = i64::try_from(configuration.max_duration_seconds)
        .map_err(|_| Error::invalid("max_duration_seconds is too large"))?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "UPDATE repositories SET \
             image = ?2, max_duration_seconds = ?3, project_check = ?4 \
         WHERE id = ?1",
        params![
            repository_id,
            configuration.image,
            max_duration_seconds,
            project_check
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
    let repository = get_repository(connection, repository_id)?;
    let (Some(owner), Some(name), Some(base_branch)) =
        (repository.owner, repository.name, repository.base_branch)
    else {
        return Ok(None);
    };
    Ok(Some(DeliverySettings {
        owner,
        name,
        base_branch,
        trusted_reviewers: repository.trusted_reviewers.unwrap_or_default(),
        checks: repository.checks.unwrap_or_default(),
        wake_command: repository.wake_command,
        merge_method: repository.merge_method.unwrap_or_default(),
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
        "UPDATE repositories SET \
             owner = ?2, name = ?3, base_branch = ?4, merge_method = ?5, \
             trusted_reviewers = ?6, checks = ?7, wake_command = ?8 \
         WHERE id = ?1",
        params![
            repository_id,
            settings.owner,
            settings.name,
            settings.base_branch,
            settings.merge_method.as_str(),
            trusted_reviewers,
            checks,
            settings.wake_command
        ],
    )?;
    transaction.commit()?;
    Ok(settings.clone())
}

/// Apply one partial repository update while leaving every omitted setting intact.
pub fn update_repository(
    connection: &mut Connection,
    repository_id: i64,
    update: &RepositoryUpdate,
) -> Result<Repository> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = get_repository(&transaction, repository_id)?;

    let image = match &update.image {
        Some(Some(image)) => {
            validate_text("image", image)?;
            Some(image.clone())
        }
        Some(None) => None,
        None => current.image.clone(),
    };
    let max_duration_seconds = match update.max_duration_seconds {
        Some(Some(value)) => {
            if value == 0 {
                return Err(Error::invalid("max_duration_seconds must be positive"));
            }
            Some(value)
        }
        Some(None) => None,
        None => current.max_duration_seconds,
    };
    let project_check = match &update.project_check {
        Some(Some(update)) => {
            let command = update
                .command
                .clone()
                .or_else(|| {
                    current
                        .project_check
                        .as_ref()
                        .map(|check| check.command.clone())
                })
                .ok_or_else(|| {
                    Error::invalid("project_check command is required for the first configuration")
                })?;
            let timeout_ms = update
                .timeout_ms
                .or_else(|| current.project_check.as_ref().map(|check| check.timeout_ms))
                .unwrap_or(DEFAULT_PROJECT_CHECK_TIMEOUT_MS);
            validate_check("project_check", &command, timeout_ms)?;
            Some(ProjectCheck {
                command,
                timeout_ms,
            })
        }
        Some(None) => None,
        None => current.project_check.clone(),
    };
    let author_name = update_string(
        "author_name",
        &update.author_name,
        current.author_name.clone(),
    )?;
    let author_email = update_string(
        "author_email",
        &update.author_email,
        current.author_email.clone(),
    )?;
    let implementer_command = update_string(
        "implementer_command",
        &update.implementer_command,
        current.implementer_command.clone(),
    )?;
    let implementer_args = match &update.implementer_args {
        Some(value) => {
            let value = value.clone();
            if let Some(arguments) = &value {
                for argument in arguments {
                    validate_text("implementer_args", argument)?;
                }
            }
            value
        }
        None => current.implementer_args.clone(),
    };
    let owner = update_string("owner", &update.owner, current.owner.clone())?;
    let name = update_string("name", &update.name, current.name.clone())?;
    let base_branch = update_string(
        "base_branch",
        &update.base_branch,
        current.base_branch.clone(),
    )?;
    let merge_method = match update.merge_method {
        Some(value) => value,
        None => current.merge_method,
    };
    let trusted_reviewers = update_list(
        "trusted_reviewers",
        &update.trusted_reviewers,
        current.trusted_reviewers.clone(),
    )?;
    let checks = update_list("checks", &update.checks, current.checks.clone())?;
    let wake_command = update_string(
        "wake_command",
        &update.wake_command,
        current.wake_command.clone(),
    )?;

    let project_check = project_check
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let implementer_args = implementer_args
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let trusted_reviewers = trusted_reviewers
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let checks = checks.as_ref().map(serde_json::to_string).transpose()?;
    let max_duration_seconds = max_duration_seconds
        .map(|value| {
            i64::try_from(value).map_err(|_| Error::invalid("max_duration_seconds is too large"))
        })
        .transpose()?;

    transaction.execute(
        "UPDATE repositories SET \
             image = ?2, max_duration_seconds = ?3, project_check = ?4, \
             author_name = ?5, author_email = ?6, implementer_command = ?7, \
             implementer_args = ?8, owner = ?9, name = ?10, base_branch = ?11, \
             merge_method = ?12, trusted_reviewers = ?13, checks = ?14, wake_command = ?15 \
         WHERE id = ?1",
        params![
            repository_id,
            image,
            max_duration_seconds,
            project_check,
            author_name,
            author_email,
            implementer_command,
            implementer_args,
            owner,
            name,
            base_branch,
            merge_method.map(MergeMethod::as_str),
            trusted_reviewers,
            checks,
            wake_command
        ],
    )?;
    let repository = get_repository(&transaction, repository_id)?;
    transaction.commit()?;
    Ok(repository)
}

fn update_string(
    field: &str,
    update: &Option<Option<String>>,
    current: Option<String>,
) -> Result<Option<String>> {
    match update {
        Some(Some(value)) => {
            validate_text(field, value)?;
            Ok(Some(value.clone()))
        }
        Some(None) => Ok(None),
        None => Ok(current),
    }
}

fn update_list(
    field: &str,
    update: &Option<Option<Vec<String>>>,
    current: Option<Vec<String>>,
) -> Result<Option<Vec<String>>> {
    match update {
        Some(Some(values)) => {
            for value in values {
                validate_text(field, value)?;
            }
            Ok(Some(values.clone()))
        }
        Some(None) => Ok(None),
        None => Ok(current),
    }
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
                merge_method: MergeMethod::Merge,
            },
        )
        .expect_err("blank owner");
        assert!(matches!(error, crate::error::Error::Invalid(_)));
    }

    #[test]
    fn explicit_json_null_clears_an_optional_setting() {
        let update: RepositoryUpdate =
            serde_json::from_value(serde_json::json!({ "wake_command": null }))
                .expect("nullable update");
        assert_eq!(update.wake_command, Some(None));

        let update: RepositoryUpdate =
            serde_json::from_value(serde_json::json!({ "wake_command": "wake" }))
                .expect("present update");
        assert_eq!(update.wake_command, Some(Some("wake".to_owned())));

        let update: RepositoryUpdate =
            serde_json::from_value(serde_json::json!({})).expect("omitted update");
        assert_eq!(update.wake_command, None);
    }

    #[test]
    fn explicit_json_null_distinguishes_clearing_from_omission_for_every_optional() {
        let update: RepositoryUpdate = serde_json::from_value(serde_json::json!({
            "image": null,
            "max_duration_seconds": null,
            "project_check": null,
            "author_name": null,
            "author_email": null,
            "implementer_command": null,
            "implementer_args": null,
            "owner": null,
            "name": null,
            "base_branch": null,
            "merge_method": null,
            "trusted_reviewers": null,
            "checks": null,
            "wake_command": null,
        }))
        .expect("nullable update");
        assert_eq!(update.image, Some(None));
        assert_eq!(update.max_duration_seconds, Some(None));
        assert!(matches!(update.project_check.as_ref(), Some(None)));
        assert_eq!(update.author_name, Some(None));
        assert_eq!(update.author_email, Some(None));
        assert_eq!(update.implementer_command, Some(None));
        assert_eq!(update.implementer_args, Some(None));
        assert_eq!(update.owner, Some(None));
        assert_eq!(update.name, Some(None));
        assert_eq!(update.base_branch, Some(None));
        assert_eq!(update.merge_method, Some(None));
        assert_eq!(update.trusted_reviewers, Some(None));
        assert_eq!(update.checks, Some(None));
        assert_eq!(update.wake_command, Some(None));

        let omitted: RepositoryUpdate =
            serde_json::from_value(serde_json::json!({})).expect("omitted update");
        assert_eq!(omitted.image, None);
        assert_eq!(omitted.max_duration_seconds, None);
        assert!(omitted.project_check.is_none());
        assert_eq!(omitted.author_name, None);
        assert_eq!(omitted.author_email, None);
        assert_eq!(omitted.implementer_command, None);
        assert_eq!(omitted.implementer_args, None);
        assert_eq!(omitted.owner, None);
        assert_eq!(omitted.name, None);
        assert_eq!(omitted.base_branch, None);
        assert_eq!(omitted.merge_method, None);
        assert_eq!(omitted.trusted_reviewers, None);
        assert_eq!(omitted.checks, None);
        assert_eq!(omitted.wake_command, None);
    }

    #[test]
    fn initial_configuration_defaults_duration_and_later_partials_preserve_explicit_duration() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        let initial = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("image".to_owned())),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: None,
                })),
                ..RepositoryUpdate::default()
            },
        )
        .expect("initial configuration");
        assert_eq!(initial.max_duration_seconds, Some(3600));

        let explicit = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                max_duration_seconds: Some(Some(90)),
                ..RepositoryUpdate::default()
            },
        )
        .expect("explicit duration");
        assert_eq!(explicit.max_duration_seconds, Some(90));

        let partial = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("next-image".to_owned())),
                ..RepositoryUpdate::default()
            },
        )
        .expect("partial update");
        assert_eq!(partial.max_duration_seconds, Some(90));
    }

    #[test]
    fn cleared_duration_stays_cleared_when_sandbox_settings_change_later() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        let initial = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("image".to_owned())),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: None,
                })),
                ..RepositoryUpdate::default()
            },
        )
        .expect("initial configuration");
        assert_eq!(
            initial.max_duration_seconds,
            Some(super::DEFAULT_MAX_DURATION_SECONDS)
        );

        let cleared = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                max_duration_seconds: Some(None),
                ..RepositoryUpdate::default()
            },
        )
        .expect("cleared duration");
        assert_eq!(cleared.max_duration_seconds, None);

        let changed_image = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("next-image".to_owned())),
                ..RepositoryUpdate::default()
            },
        )
        .expect("image update");
        assert_eq!(changed_image.max_duration_seconds, None);
        assert_eq!(changed_image.image.as_deref(), Some("next-image"));

        let changed_check = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("false".to_owned()),
                    timeout_ms: None,
                })),
                ..RepositoryUpdate::default()
            },
        )
        .expect("check update");
        assert_eq!(changed_check.max_duration_seconds, None);
        assert_eq!(
            changed_check
                .project_check
                .as_ref()
                .map(|check| check.command.as_str()),
            Some("false")
        );
    }

    #[test]
    fn clearing_all_sandbox_settings_leaves_restored_fields_ineligible() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("image".to_owned())),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: None,
                })),
                ..RepositoryUpdate::default()
            },
        )
        .expect("initial configuration");

        let cleared = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(None),
                max_duration_seconds: Some(None),
                project_check: Some(None),
                ..RepositoryUpdate::default()
            },
        )
        .expect("cleared sandbox settings");
        assert_eq!(cleared.image, None);
        assert_eq!(cleared.max_duration_seconds, None);
        assert_eq!(cleared.project_check, None);

        let restored = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("restored-image".to_owned())),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: None,
                })),
                ..RepositoryUpdate::default()
            },
        )
        .expect("restored sandbox fields");
        assert_eq!(restored.image.as_deref(), Some("restored-image"));
        assert_eq!(restored.max_duration_seconds, None);
        assert_eq!(
            restored
                .project_check
                .as_ref()
                .map(|check| check.command.as_str()),
            Some("true")
        );
        assert_eq!(
            get_repository_configuration(&connection, repository.id).expect("configuration"),
            None
        );

        admit_task(
            &mut connection,
            repository.id,
            "0123456789abcdef0123456789abcdef01234567",
            Vec::new(),
            TaskAuthorization { merge: false },
        )
        .expect("queued task");
        let snapshots = reconciliation_snapshots(&connection).expect("snapshots");
        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.repository_id == repository.id)
            .expect("repository snapshot");
        assert!(!snapshot.configured);
        assert_eq!(snapshot.queued.len(), 1);
        assert_eq!(
            crate::reconcile::decide(snapshot),
            crate::reconcile::Decision::Idle
        );
    }

    #[test]
    fn partial_updates_preserve_omitted_settings_and_can_clear_optionals() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("image".to_owned())),
                max_duration_seconds: Some(Some(60)),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: Some(1000),
                })),
                author_name: Some(Some("Author".to_owned())),
                author_email: Some(Some("author@example.invalid".to_owned())),
                wake_command: Some(Some("wake".to_owned())),
                ..RepositoryUpdate::default()
            },
        )
        .expect("initial update");

        let updated = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("next-image".to_owned())),
                wake_command: Some(None),
                ..RepositoryUpdate::default()
            },
        )
        .expect("partial update");
        assert_eq!(updated.image.as_deref(), Some("next-image"));
        assert_eq!(updated.max_duration_seconds, Some(60));
        assert_eq!(updated.author_name.as_deref(), Some("Author"));
        assert_eq!(updated.wake_command, None);
        assert_eq!(
            updated
                .project_check
                .as_ref()
                .map(|check| check.command.as_str()),
            Some("true")
        );
    }

    #[test]
    fn null_clears_selected_options_and_keeps_unrelated_settings() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                image: Some(Some("image".to_owned())),
                max_duration_seconds: Some(Some(60)),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: Some(1000),
                })),
                author_name: Some(Some("Author".to_owned())),
                author_email: Some(Some("author@example.invalid".to_owned())),
                implementer_command: Some(Some("opencode".to_owned())),
                implementer_args: Some(Some(vec!["run".to_owned()])),
                owner: Some(Some("acme".to_owned())),
                name: Some(Some("widgets".to_owned())),
                base_branch: Some(Some("main".to_owned())),
                merge_method: Some(Some(MergeMethod::Squash)),
                trusted_reviewers: Some(Some(vec!["compte-rendu".to_owned()])),
                checks: Some(Some(vec!["ci".to_owned()])),
                wake_command: Some(Some("wake".to_owned())),
            },
        )
        .expect("initial update");

        let update: RepositoryUpdate = serde_json::from_value(serde_json::json!({
            "project_check": null,
            "merge_method": null,
        }))
        .expect("nullable update");
        let cleared = update_repository(&mut connection, repository.id, &update).expect("clearing");

        assert_eq!(cleared.project_check, None);
        assert_eq!(cleared.merge_method, None);
        assert_eq!(cleared.image.as_deref(), Some("image"));
        assert_eq!(cleared.max_duration_seconds, Some(60));
        assert_eq!(cleared.author_name.as_deref(), Some("Author"));
        assert_eq!(
            cleared.author_email.as_deref(),
            Some("author@example.invalid")
        );
        assert_eq!(cleared.implementer_command.as_deref(), Some("opencode"));
        assert_eq!(
            cleared.implementer_args,
            Some(vec!["run".to_owned()]),
            "clearing selected options must leave unrelated settings intact"
        );
        assert_eq!(cleared.owner.as_deref(), Some("acme"));
        assert_eq!(cleared.name.as_deref(), Some("widgets"));
        assert_eq!(cleared.base_branch.as_deref(), Some("main"));
        assert_eq!(
            cleared.trusted_reviewers,
            Some(vec!["compte-rendu".to_owned()])
        );
        assert_eq!(cleared.checks, Some(vec!["ci".to_owned()]));
        assert_eq!(cleared.wake_command.as_deref(), Some("wake"));

        let omitted = update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                author_name: Some(Some("Next Author".to_owned())),
                ..RepositoryUpdate::default()
            },
        )
        .expect("omitted options");
        assert_eq!(omitted.project_check, None);
        assert_eq!(omitted.merge_method, None);
        assert_eq!(omitted.author_name.as_deref(), Some("Next Author"));
        assert_eq!(omitted.image.as_deref(), Some("image"));
        assert_eq!(omitted.wake_command.as_deref(), Some("wake"));
    }
}
