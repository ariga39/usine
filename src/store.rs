use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::git;
use crate::model::{
    ActivationRecord, ActivationSeed, CheckResult, DeliveryDecisionRecord, DeliveryRecord,
    DeliveryReviewRecord, PendingDecisionRecord, RepositoryChecksInput, RepositoryChecksRecord,
    RepositoryDeliveryInput, RepositoryDeliveryRecord, RepositoryRecord, RepositoryRegistration,
    TaskAuthorization, TaskContract, TaskRecord, activation_purpose, activation_state, decision,
};
use crate::{DATABASE_FILE_NAME, LEGACY_DATABASE_FILE_NAME};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS repositories (
    id TEXT PRIMARY KEY NOT NULL,
    path TEXT NOT NULL,
    writer_identity TEXT NOT NULL,
    owner TEXT,
    name TEXT,
    base_branch TEXT
);

CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY NOT NULL,
    repository_id TEXT NOT NULL REFERENCES repositories(id),
    base_sha TEXT NOT NULL,
    instructions TEXT NOT NULL,
    acceptance TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS writer_leases (
    writer_identity TEXT PRIMARY KEY NOT NULL,
    repository_id TEXT NOT NULL REFERENCES repositories(id),
    task_id TEXT NOT NULL UNIQUE REFERENCES tasks(id),
    activation_id INTEGER
);

CREATE TABLE IF NOT EXISTS repository_checks (
    repository_id TEXT PRIMARY KEY NOT NULL REFERENCES repositories(id),
    project_check TEXT NOT NULL,
    acceptance_checks TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS activations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    repository_id TEXT NOT NULL REFERENCES repositories(id),
    state TEXT NOT NULL,
    terminal_name TEXT NOT NULL,
    owner_key TEXT NOT NULL,
    worktree_path TEXT NOT NULL,
    brief_path TEXT NOT NULL,
    candidate_sha TEXT,
    failure TEXT,
    purpose TEXT NOT NULL DEFAULT 'implementation',
    source_sha TEXT,
    review_id INTEGER
);

CREATE TABLE IF NOT EXISTS check_results (
    activation_id INTEGER NOT NULL REFERENCES activations(id),
    position INTEGER NOT NULL,
    kind TEXT NOT NULL,
    command TEXT NOT NULL,
    timeout_seconds INTEGER,
    exit_code INTEGER,
    timed_out INTEGER NOT NULL,
    stdout TEXT NOT NULL,
    stderr TEXT NOT NULL,
    tracked_changes TEXT NOT NULL,
    PRIMARY KEY (activation_id, position)
);

CREATE TABLE IF NOT EXISTS repository_delivery (
    repository_id TEXT PRIMARY KEY NOT NULL REFERENCES repositories(id),
    trusted_reviewers TEXT NOT NULL,
    required_checks TEXT NOT NULL,
    orchestrator_terminal TEXT
);

CREATE TABLE IF NOT EXISTS deliveries (
    task_id TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id),
    repository_id TEXT NOT NULL REFERENCES repositories(id),
    branch TEXT NOT NULL,
    pr_number INTEGER,
    candidate_sha TEXT,
    head_sha TEXT,
    state TEXT NOT NULL,
    detail TEXT
);

CREATE TABLE IF NOT EXISTS delivery_reviews (
    task_id TEXT NOT NULL,
    sha TEXT NOT NULL,
    review_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    author_id INTEGER NOT NULL,
    author_login TEXT NOT NULL,
    trusted INTEGER NOT NULL,
    body TEXT NOT NULL,
    submitted_at TEXT,
    PRIMARY KEY (task_id, sha, review_id)
);

CREATE TABLE IF NOT EXISTS delivery_decisions (
    task_id TEXT NOT NULL,
    sha TEXT NOT NULL,
    review_id INTEGER NOT NULL,
    decision TEXT NOT NULL,
    rationale TEXT NOT NULL,
    PRIMARY KEY (task_id, sha, review_id)
);

CREATE TABLE IF NOT EXISTS delivery_wakes (
    task_id TEXT NOT NULL,
    sha TEXT NOT NULL,
    review_id INTEGER NOT NULL,
    payload_path TEXT NOT NULL,
    woken INTEGER NOT NULL,
    PRIMARY KEY (task_id, sha, review_id)
);
"#;

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(state_directory: &Path) -> Result<Self> {
        fs::create_dir_all(state_directory)?;
        let state_directory = fs::canonicalize(state_directory)?;
        let database_path = state_directory.join(DATABASE_FILE_NAME);
        let legacy_path = state_directory.join(LEGACY_DATABASE_FILE_NAME);
        if aliases_legacy_database(&database_path, &legacy_path)? {
            return Err(Error::Validation(format!(
                "state database '{}' is the same file as the legacy TypeScript database '{}'; remove the alias and use a separate state directory",
                database_path.display(),
                legacy_path.display(),
            )));
        }
        let flags = OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let connection = Connection::open_with_flags(database_path, flags)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(SCHEMA)?;
        ensure_lease_activation_column(&connection)?;
        ensure_task_authorization_column(&connection)?;
        ensure_activation_round_columns(&connection)?;
        connection.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS activations_repair_key
                 ON activations(task_id, source_sha, review_id)
                 WHERE review_id IS NOT NULL;",
        )?;
        Ok(Self { connection })
    }

    pub fn register_repository(
        &mut self,
        registration: &RepositoryRegistration,
    ) -> Result<RepositoryRecord> {
        registration.validate()?;
        let inspected = git::inspect(&registration.path)?;
        let record = RepositoryRecord {
            id: registration.id.clone(),
            path: inspected.path,
            writer_identity: inspected.writer_identity,
            owner: registration.owner.clone(),
            name: registration.name.clone(),
            base_branch: registration.base_branch.clone(),
        };
        if let Some(existing) = self.find_repository(&registration.id)? {
            if existing.path != record.path {
                return Err(Error::Conflict(format!(
                    "repository '{}' is already registered at '{}' and cannot move to '{}'",
                    registration.id, existing.path, record.path
                )));
            }
            if existing.writer_identity != record.writer_identity {
                return Err(Error::Conflict(format!(
                    "repository '{}' writer identity no longer matches its registration",
                    registration.id
                )));
            }
            let owner = fill_optional("owner", existing.owner.clone(), record.owner.clone())?;
            let name = fill_optional("name", existing.name.clone(), record.name.clone())?;
            let base_branch = fill_optional(
                "baseBranch",
                existing.base_branch.clone(),
                record.base_branch.clone(),
            )?;
            let updated = RepositoryRecord {
                id: existing.id.clone(),
                path: existing.path.clone(),
                writer_identity: existing.writer_identity.clone(),
                owner,
                name,
                base_branch,
            };
            if updated == existing {
                return Ok(existing);
            }
            self.connection.execute(
                "UPDATE repositories SET owner = ?1, name = ?2, base_branch = ?3
                 WHERE id = ?4",
                params![updated.owner, updated.name, updated.base_branch, updated.id,],
            )?;
            return Ok(updated);
        }
        self.connection.execute(
            "INSERT INTO repositories (id, path, writer_identity, owner, name, base_branch)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.id,
                record.path,
                record.writer_identity,
                record.owner,
                record.name,
                record.base_branch,
            ],
        )?;
        Ok(record)
    }

    pub fn repository(&self, id: &str) -> Result<RepositoryRecord> {
        self.find_repository(id)?.ok_or_else(|| Error::NotFound {
            kind: "repository",
            id: id.to_owned(),
        })
    }

    pub fn admit_task(&mut self, contract: &TaskContract) -> Result<TaskRecord> {
        contract.validate()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let writer_identity = transaction
            .query_row(
                "SELECT writer_identity FROM repositories WHERE id = ?1",
                [&contract.repository_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound {
                kind: "repository",
                id: contract.repository_id.clone(),
            })?;
        let duplicate = transaction
            .query_row(
                "SELECT id FROM tasks WHERE id = ?1",
                [&contract.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if duplicate.is_some() {
            return Err(Error::Conflict(format!(
                "task '{}' already exists",
                contract.id
            )));
        }
        let lease = transaction
            .query_row(
                "SELECT task_id, repository_id FROM writer_leases WHERE writer_identity = ?1",
                [&writer_identity],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((task_id, repository_id)) = lease {
            return Err(Error::Conflict(format!(
                "repository '{repository_id}' already has active writer task '{task_id}'"
            )));
        }
        let acceptance = serde_json::to_string(&contract.acceptance)?;
        let authorization = serde_json::to_string(&contract.authorization)?;
        transaction.execute(
            "INSERT INTO tasks (id, repository_id, base_sha, instructions, acceptance, authorization)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                contract.id,
                contract.repository_id,
                contract.base_sha,
                contract.instructions,
                acceptance,
                authorization,
            ],
        )?;
        transaction.execute(
            "INSERT INTO writer_leases (writer_identity, repository_id, task_id)
             VALUES (?1, ?2, ?3)",
            params![writer_identity, contract.repository_id, contract.id],
        )?;
        transaction.commit()?;
        Ok(TaskRecord {
            id: contract.id.clone(),
            repository_id: contract.repository_id.clone(),
            base_sha: contract.base_sha.clone(),
            instructions: contract.instructions.clone(),
            acceptance: contract.acceptance.clone(),
            authorization: contract.authorization.clone(),
        })
    }

    pub fn task(&self, id: &str) -> Result<TaskRecord> {
        let stored = self
            .connection
            .query_row(
                "SELECT id, repository_id, base_sha, instructions, acceptance, authorization
                 FROM tasks WHERE id = ?1",
                [id],
                |row| {
                    Ok(StoredTask {
                        id: row.get(0)?,
                        repository_id: row.get(1)?,
                        base_sha: row.get(2)?,
                        instructions: row.get(3)?,
                        acceptance: row.get(4)?,
                        authorization: row.get(5)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| Error::NotFound {
                kind: "task",
                id: id.to_owned(),
            })?;
        let acceptance: Vec<String> = serde_json::from_str(&stored.acceptance)?;
        let authorization: TaskAuthorization = serde_json::from_str(&stored.authorization)?;
        Ok(TaskRecord {
            id: stored.id,
            repository_id: stored.repository_id,
            base_sha: stored.base_sha,
            instructions: stored.instructions,
            acceptance,
            authorization,
        })
    }

    pub fn set_repository_checks(
        &mut self,
        repository_id: &str,
        checks: &RepositoryChecksInput,
    ) -> Result<RepositoryChecksRecord> {
        checks.validate()?;
        let exists = self
            .connection
            .query_row(
                "SELECT 1 FROM repositories WHERE id = ?1",
                [repository_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(Error::NotFound {
                kind: "repository",
                id: repository_id.to_owned(),
            });
        }
        let project_check = serde_json::to_string(&checks.project_check)?;
        let acceptance_checks = serde_json::to_string(&checks.acceptance_checks)?;
        self.connection.execute(
            "INSERT INTO repository_checks (repository_id, project_check, acceptance_checks)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(repository_id) DO UPDATE SET
                project_check = excluded.project_check,
                acceptance_checks = excluded.acceptance_checks",
            params![repository_id, project_check, acceptance_checks],
        )?;
        Ok(RepositoryChecksRecord {
            repository_id: repository_id.to_owned(),
            project_check: checks.project_check.clone(),
            acceptance_checks: checks.acceptance_checks.clone(),
        })
    }

    pub fn repository_checks(&self, repository_id: &str) -> Result<Option<RepositoryChecksRecord>> {
        let stored = self
            .connection
            .query_row(
                "SELECT project_check, acceptance_checks
                 FROM repository_checks WHERE repository_id = ?1",
                [repository_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((project_check, acceptance_checks)) = stored else {
            return Ok(None);
        };
        Ok(Some(RepositoryChecksRecord {
            repository_id: repository_id.to_owned(),
            project_check: serde_json::from_str(&project_check)?,
            acceptance_checks: serde_json::from_str(&acceptance_checks)?,
        }))
    }

    /// Release only the lease claimed by this activation. A stale activation must
    /// not release a lease that a newer activation already owns.
    pub fn release_task_lease(&mut self, task_id: &str, activation_id: i64) -> Result<()> {
        self.connection.execute(
            "DELETE FROM writer_leases WHERE task_id = ?1 AND activation_id = ?2",
            params![task_id, activation_id],
        )?;
        Ok(())
    }

    pub fn active_activation(&self, task_id: &str) -> Result<Option<ActivationRow>> {
        self.connection
            .query_row(
                "SELECT id, task_id, repository_id, state, terminal_name, owner_key,
                        worktree_path, brief_path, candidate_sha, failure, purpose,
                        source_sha, review_id
                 FROM activations
                 WHERE task_id = ?1 AND state IN (?2, ?3, ?4)
                 ORDER BY id DESC LIMIT 1",
                params![
                    task_id,
                    activation_state::RUNNING,
                    activation_state::CHECKING,
                    activation_state::CANCELLING
                ],
                activation_row_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn latest_activation(&self, task_id: &str) -> Result<Option<ActivationRecord>> {
        let row = self
            .connection
            .query_row(
                "SELECT id, task_id, repository_id, state, terminal_name, owner_key,
                        worktree_path, brief_path, candidate_sha, failure, purpose,
                        source_sha, review_id
                 FROM activations WHERE task_id = ?1
                 ORDER BY id DESC LIMIT 1",
                [task_id],
                activation_row_from_row,
            )
            .optional()?;
        row.map(|row| self.activation_record(row)).transpose()
    }

    pub fn latest_activation_row(&self, task_id: &str) -> Result<Option<ActivationRow>> {
        self.connection
            .query_row(
                "SELECT id, task_id, repository_id, state, terminal_name, owner_key,
                        worktree_path, brief_path, candidate_sha, failure, purpose,
                        source_sha, review_id
                 FROM activations WHERE task_id = ?1
                 ORDER BY id DESC LIMIT 1",
                [task_id],
                activation_row_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn latest_accepted_activation(&self, task_id: &str) -> Result<Option<ActivationRow>> {
        self.connection
            .query_row(
                "SELECT id, task_id, repository_id, state, terminal_name, owner_key,
                        worktree_path, brief_path, candidate_sha, failure, purpose,
                        source_sha, review_id
                 FROM activations
                 WHERE task_id = ?1 AND state = ?2
                 ORDER BY id DESC LIMIT 1",
                params![task_id, activation_state::ACCEPTED],
                activation_row_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn activation_for_review(
        &self,
        task_id: &str,
        source_sha: &str,
        review_id: i64,
    ) -> Result<Option<ActivationRow>> {
        self.connection
            .query_row(
                "SELECT id, task_id, repository_id, state, terminal_name, owner_key,
                        worktree_path, brief_path, candidate_sha, failure, purpose,
                        source_sha, review_id
                 FROM activations
                 WHERE task_id = ?1 AND source_sha = ?2 AND review_id = ?3
                 ORDER BY id DESC LIMIT 1",
                params![task_id, source_sha, review_id],
                activation_row_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn create_activation(
        &mut self,
        task_id: &str,
        repository_id: &str,
        owner_key: &str,
        layout: impl FnOnce(i64) -> Result<(String, String, String)>,
    ) -> Result<ActivationRow> {
        let task = self.task(task_id)?;
        let seed = ActivationSeed {
            purpose: activation_purpose::IMPLEMENTATION.to_owned(),
            source_sha: task.base_sha,
            review_id: None,
        };
        self.create_activation_round(task_id, repository_id, owner_key, &seed, layout)
    }

    pub fn create_activation_round(
        &mut self,
        task_id: &str,
        repository_id: &str,
        owner_key: &str,
        seed: &ActivationSeed,
        layout: impl FnOnce(i64) -> Result<(String, String, String)>,
    ) -> Result<ActivationRow> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task_repository = transaction
            .query_row(
                "SELECT repository_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound {
                kind: "task",
                id: task_id.to_owned(),
            })?;
        if task_repository != repository_id {
            return Err(Error::Conflict(format!(
                "task '{task_id}' does not belong to repository '{repository_id}'"
            )));
        }
        let active = transaction
            .query_row(
                "SELECT id FROM activations
                 WHERE task_id = ?1 AND state IN (?2, ?3, ?4) LIMIT 1",
                params![
                    task_id,
                    activation_state::RUNNING,
                    activation_state::CHECKING,
                    activation_state::CANCELLING
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        if let Some(active) = active {
            return Err(Error::Conflict(format!(
                "task '{task_id}' already has active activation {active}"
            )));
        }
        let writer_identity = transaction
            .query_row(
                "SELECT writer_identity FROM repositories WHERE id = ?1",
                [repository_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound {
                kind: "repository",
                id: repository_id.to_owned(),
            })?;
        let lease_task = transaction
            .query_row(
                "SELECT task_id FROM writer_leases WHERE writer_identity = ?1",
                [&writer_identity],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(ref current) = lease_task {
            if current != task_id {
                return Err(Error::Conflict(format!(
                    "repository '{repository_id}' already has active writer task '{current}'"
                )));
            }
        }
        transaction.execute(
            "INSERT INTO activations
                (task_id, repository_id, state, terminal_name, owner_key, worktree_path,
                 brief_path, purpose, source_sha, review_id)
             VALUES (?1, ?2, ?3, '', ?4, '', '', ?5, ?6, ?7)",
            params![
                task_id,
                repository_id,
                activation_state::RUNNING,
                owner_key,
                seed.purpose,
                seed.source_sha,
                seed.review_id,
            ],
        )?;
        let id = transaction.last_insert_rowid();
        if lease_task.is_some() {
            transaction.execute(
                "UPDATE writer_leases SET activation_id = ?1
                 WHERE writer_identity = ?2 AND task_id = ?3",
                params![id, writer_identity, task_id],
            )?;
        } else {
            transaction.execute(
                "INSERT INTO writer_leases
                    (writer_identity, repository_id, task_id, activation_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![writer_identity, repository_id, task_id, id],
            )?;
        }
        let (terminal_name, worktree_path, brief_path) = layout(id)?;
        transaction.execute(
            "UPDATE activations SET terminal_name = ?1, worktree_path = ?2, brief_path = ?3
             WHERE id = ?4",
            params![terminal_name, worktree_path, brief_path, id],
        )?;
        transaction.commit()?;
        Ok(ActivationRow {
            id,
            task_id: task_id.to_owned(),
            repository_id: repository_id.to_owned(),
            state: activation_state::RUNNING.to_owned(),
            terminal_name,
            owner_key: owner_key.to_owned(),
            worktree_path,
            brief_path,
            candidate_sha: None,
            failure: None,
            purpose: seed.purpose.clone(),
            source_sha: Some(seed.source_sha.clone()),
            review_id: seed.review_id,
        })
    }

    /// Run an external effect only while this activation still owns checking.
    /// Cancellation uses the same write lock, so it cannot interleave with the effect.
    pub fn with_checking_activation<T>(
        &mut self,
        activation_id: i64,
        operation: impl FnOnce() -> Result<T>,
    ) -> Result<Option<T>> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = transaction
            .query_row(
                "SELECT state FROM activations WHERE id = ?1",
                [activation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if state.as_deref() != Some(activation_state::CHECKING) {
            transaction.commit()?;
            return Ok(None);
        }
        let value = operation()?;
        transaction.commit()?;
        Ok(Some(value))
    }

    /// Record the candidate and enter checking in one durable statement.
    pub fn freeze_candidate(&mut self, activation_id: i64, sha: &str) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE activations SET candidate_sha = ?1, state = ?2
             WHERE id = ?3 AND state = ?4 AND candidate_sha IS NULL",
            params![
                sha,
                activation_state::CHECKING,
                activation_id,
                activation_state::RUNNING
            ],
        )?;
        Ok(changed == 1)
    }

    pub fn finish_activation(
        &mut self,
        activation_id: i64,
        state: &str,
        failure: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE activations SET state = ?1, failure = ?2
             WHERE id = ?3 AND state IN (?4, ?5)",
            params![
                state,
                failure,
                activation_id,
                activation_state::RUNNING,
                activation_state::CHECKING
            ],
        )?;
        Ok(())
    }

    pub fn finish_activation_and_release(
        &mut self,
        activation_id: i64,
        task_id: &str,
        state: &str,
        failure: Option<&str>,
    ) -> Result<bool> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE activations SET state = ?1, failure = ?2
             WHERE id = ?3 AND state IN (?4, ?5)",
            params![
                state,
                failure,
                activation_id,
                activation_state::RUNNING,
                activation_state::CHECKING
            ],
        )?;
        if changed == 1 {
            transaction.execute(
                "DELETE FROM writer_leases WHERE task_id = ?1 AND activation_id = ?2",
                params![task_id, activation_id],
            )?;
        }
        transaction.commit()?;
        Ok(changed == 1)
    }

    pub fn activation_is_cancelled(&self, activation_id: i64) -> Result<bool> {
        let state = self
            .connection
            .query_row(
                "SELECT state FROM activations WHERE id = ?1",
                [activation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(matches!(
            state.as_deref(),
            Some(activation_state::CANCELLING | activation_state::CANCELLED)
        ))
    }

    /// Request cancellation without claiming the teardown. The owning activation
    /// completes the transition only after its terminal, worktree and checks stop.
    pub fn cancel_activation(&mut self, task_id: &str) -> Result<Option<ActivationRow>> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let activation = transaction
            .query_row(
                "SELECT id, task_id, repository_id, state, terminal_name, owner_key,
                        worktree_path, brief_path, candidate_sha, failure, purpose,
                        source_sha, review_id
                 FROM activations
                 WHERE task_id = ?1 AND state IN (?2, ?3, ?4)
                 ORDER BY id DESC LIMIT 1",
                params![
                    task_id,
                    activation_state::RUNNING,
                    activation_state::CHECKING,
                    activation_state::CANCELLING
                ],
                activation_row_from_row,
            )
            .optional()?;
        let Some(mut activation) = activation else {
            transaction.commit()?;
            return Ok(None);
        };
        if activation.state != activation_state::CANCELLING {
            let changed = transaction.execute(
                "UPDATE activations SET state = ?1, failure = ?2
                 WHERE id = ?3 AND state IN (?4, ?5)",
                params![
                    activation_state::CANCELLING,
                    "activation cancellation requested",
                    activation.id,
                    activation_state::RUNNING,
                    activation_state::CHECKING
                ],
            )?;
            if changed != 1 {
                transaction.commit()?;
                return Ok(None);
            }
            activation.state = activation_state::CANCELLING.to_owned();
            activation.failure = Some("activation cancellation requested".to_owned());
        }
        transaction.commit()?;
        Ok(Some(activation))
    }

    /// Complete a requested cancellation and release only its lease. This is the
    /// owner's teardown step, not a second cancellation request.
    pub fn complete_cancellation(&mut self, activation_id: i64) -> Result<bool> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE activations SET state = ?1, failure = ?2
             WHERE id = ?3 AND state = ?4",
            params![
                activation_state::CANCELLED,
                "activation cancelled",
                activation_id,
                activation_state::CANCELLING
            ],
        )?;
        if changed == 1 {
            transaction.execute(
                "DELETE FROM writer_leases WHERE activation_id = ?1",
                [activation_id],
            )?;
        }
        transaction.commit()?;
        Ok(changed == 1)
    }

    pub fn record_check(
        &mut self,
        activation_id: i64,
        position: usize,
        check: &CheckResult,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO check_results
                (activation_id, position, kind, command, timeout_seconds, exit_code,
                 timed_out, stdout, stderr, tracked_changes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                activation_id,
                i64::try_from(position).unwrap_or(i64::MAX),
                check.kind,
                check.command,
                check
                    .timeout_seconds
                    .and_then(|value| i64::try_from(value).ok()),
                check.exit_code,
                check.timed_out,
                check.stdout,
                check.stderr,
                check.tracked_changes,
            ],
        )?;
        Ok(())
    }

    pub fn activation_record(&self, row: ActivationRow) -> Result<ActivationRecord> {
        let mut statement = self.connection.prepare(
            "SELECT kind, command, timeout_seconds, exit_code, timed_out,
                    stdout, stderr, tracked_changes
             FROM check_results WHERE activation_id = ?1 ORDER BY position",
        )?;
        let checks = statement
            .query_map([row.id], |stored| {
                Ok(CheckResult {
                    kind: stored.get(0)?,
                    command: stored.get(1)?,
                    timeout_seconds: stored
                        .get::<_, Option<i64>>(2)?
                        .and_then(|value| u64::try_from(value).ok()),
                    exit_code: stored.get(3)?,
                    timed_out: stored.get(4)?,
                    stdout: stored.get(5)?,
                    stderr: stored.get(6)?,
                    tracked_changes: stored.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ActivationRecord {
            id: row.id,
            task_id: row.task_id,
            repository_id: row.repository_id,
            purpose: row.purpose,
            state: row.state,
            terminal_name: row.terminal_name,
            candidate_sha: row.candidate_sha,
            failure: row.failure,
            checks,
        })
    }

    pub fn set_repository_delivery(
        &mut self,
        repository_id: &str,
        input: &RepositoryDeliveryInput,
    ) -> Result<RepositoryDeliveryRecord> {
        input.validate()?;
        let exists = self
            .connection
            .query_row(
                "SELECT 1 FROM repositories WHERE id = ?1",
                [repository_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(Error::NotFound {
                kind: "repository",
                id: repository_id.to_owned(),
            });
        }
        let trusted_reviewers = serde_json::to_string(&input.trusted_reviewers)?;
        let required_checks = serde_json::to_string(&input.required_checks)?;
        self.connection.execute(
            "INSERT INTO repository_delivery
                (repository_id, trusted_reviewers, required_checks, orchestrator_terminal)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(repository_id) DO UPDATE SET
                trusted_reviewers = excluded.trusted_reviewers,
                required_checks = excluded.required_checks,
                orchestrator_terminal = excluded.orchestrator_terminal",
            params![
                repository_id,
                trusted_reviewers,
                required_checks,
                input.orchestrator_terminal,
            ],
        )?;
        Ok(RepositoryDeliveryRecord {
            repository_id: repository_id.to_owned(),
            trusted_reviewers: input.trusted_reviewers.clone(),
            required_checks: input.required_checks.clone(),
            orchestrator_terminal: input.orchestrator_terminal.clone(),
        })
    }

    pub fn repository_delivery(
        &self,
        repository_id: &str,
    ) -> Result<Option<RepositoryDeliveryRecord>> {
        let stored = self
            .connection
            .query_row(
                "SELECT trusted_reviewers, required_checks, orchestrator_terminal
                 FROM repository_delivery WHERE repository_id = ?1",
                [repository_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((trusted_reviewers, required_checks, orchestrator_terminal)) = stored else {
            return Ok(None);
        };
        Ok(Some(RepositoryDeliveryRecord {
            repository_id: repository_id.to_owned(),
            trusted_reviewers: serde_json::from_str(&trusted_reviewers)?,
            required_checks: serde_json::from_str(&required_checks)?,
            orchestrator_terminal,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_delivery(
        &mut self,
        task_id: &str,
        repository_id: &str,
        branch: &str,
        pr_number: Option<u64>,
        candidate_sha: Option<&str>,
        head_sha: Option<&str>,
        state: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO deliveries
                (task_id, repository_id, branch, pr_number, candidate_sha, head_sha, state, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(task_id) DO UPDATE SET
                repository_id = excluded.repository_id,
                branch = excluded.branch,
                pr_number = COALESCE(excluded.pr_number, deliveries.pr_number),
                candidate_sha = COALESCE(excluded.candidate_sha, deliveries.candidate_sha),
                head_sha = COALESCE(excluded.head_sha, deliveries.head_sha),
                state = excluded.state,
                detail = excluded.detail",
            params![
                task_id,
                repository_id,
                branch,
                pr_number.and_then(|value| i64::try_from(value).ok()),
                candidate_sha,
                head_sha,
                state,
                detail,
            ],
        )?;
        Ok(())
    }

    pub fn record_review(&mut self, task_id: &str, review: &DeliveryReviewRecord) -> Result<()> {
        self.connection.execute(
            "INSERT OR IGNORE INTO delivery_reviews
                (task_id, sha, review_id, state, author_id, author_login, trusted, body,
                 submitted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                task_id,
                review.sha,
                review.review_id,
                review.state,
                i64::try_from(review.author_id).unwrap_or(i64::MAX),
                review.author_login,
                review.trusted,
                review.body,
                review.submitted_at,
            ],
        )?;
        Ok(())
    }

    pub fn delivery_reviews(&self, task_id: &str) -> Result<Vec<DeliveryReviewRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT sha, review_id, state, author_id, author_login, trusted, body, submitted_at
             FROM delivery_reviews WHERE task_id = ?1
             ORDER BY sha, review_id",
        )?;
        let reviews = statement
            .query_map([task_id], |row| {
                Ok(DeliveryReviewRecord {
                    sha: row.get(0)?,
                    review_id: row.get(1)?,
                    state: row.get(2)?,
                    author_id: u64::try_from(row.get::<_, i64>(3)?).unwrap_or_default(),
                    author_login: row.get(4)?,
                    trusted: row.get(5)?,
                    body: row.get(6)?,
                    submitted_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(reviews)
    }

    pub fn delivery_decision(
        &self,
        task_id: &str,
        sha: &str,
        review_id: i64,
    ) -> Result<Option<DeliveryDecisionRecord>> {
        self.connection
            .query_row(
                "SELECT sha, review_id, decision, rationale
                 FROM delivery_decisions
                 WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3",
                params![task_id, sha, review_id],
                decision_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn record_decision(
        &mut self,
        task_id: &str,
        sha: &str,
        review_id: i64,
        decision: &str,
        rationale: &str,
    ) -> Result<DeliveryDecisionRecord> {
        if !matches!(decision, decision::MERGE | decision::REPAIR) {
            return Err(Error::Validation(format!(
                "decision '{decision}' must be '{}' or '{}'",
                decision::MERGE,
                decision::REPAIR
            )));
        }
        if rationale.trim().is_empty() {
            return Err(Error::Validation(
                "decision rationale must not be blank".to_owned(),
            ));
        }
        if let Some(existing) = self.delivery_decision(task_id, sha, review_id)? {
            if existing.decision == decision && existing.rationale == rationale {
                return Ok(existing);
            }
            return Err(Error::Conflict(format!(
                "a different decision was already recorded for review {review_id} at {sha}"
            )));
        }
        self.connection.execute(
            "INSERT INTO delivery_decisions (task_id, sha, review_id, decision, rationale)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, sha, review_id, decision, rationale],
        )?;
        Ok(DeliveryDecisionRecord {
            sha: sha.to_owned(),
            review_id,
            decision: decision.to_owned(),
            rationale: rationale.to_owned(),
        })
    }

    pub fn save_wake(
        &mut self,
        task_id: &str,
        sha: &str,
        review_id: i64,
        payload_path: &str,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT OR IGNORE INTO delivery_wakes
                (task_id, sha, review_id, payload_path, woken)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![task_id, sha, review_id, payload_path],
        )?;
        Ok(())
    }

    pub fn mark_woken(&mut self, task_id: &str, sha: &str, review_id: i64) -> Result<()> {
        self.connection.execute(
            "UPDATE delivery_wakes SET woken = 1
             WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3",
            params![task_id, sha, review_id],
        )?;
        Ok(())
    }

    pub fn decision_woken(&self, task_id: &str, sha: &str, review_id: i64) -> Result<Option<bool>> {
        self.connection
            .query_row(
                "SELECT woken FROM delivery_wakes
                 WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3",
                params![task_id, sha, review_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn pending_decision(&self, task_id: &str) -> Result<Option<PendingDecisionRecord>> {
        self.connection
            .query_row(
                "SELECT w.sha, w.review_id, w.payload_path, w.woken
                 FROM delivery_wakes w
                 LEFT JOIN delivery_decisions d
                    ON d.task_id = w.task_id AND d.sha = w.sha AND d.review_id = w.review_id
                 WHERE w.task_id = ?1 AND d.decision IS NULL
                 ORDER BY w.rowid DESC LIMIT 1",
                [task_id],
                |row| {
                    Ok(PendingDecisionRecord {
                        sha: row.get(0)?,
                        review_id: row.get(1)?,
                        payload_path: row.get(2)?,
                        woken: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn latest_decision(&self, task_id: &str) -> Result<Option<DeliveryDecisionRecord>> {
        self.connection
            .query_row(
                "SELECT sha, review_id, decision, rationale
                 FROM delivery_decisions WHERE task_id = ?1
                 ORDER BY rowid DESC LIMIT 1",
                [task_id],
                decision_from_row,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn delivery(&self, task_id: &str) -> Result<Option<DeliveryRecord>> {
        let stored = self
            .connection
            .query_row(
                "SELECT repository_id, branch, pr_number, candidate_sha, head_sha, state, detail
                 FROM deliveries WHERE task_id = ?1",
                [task_id],
                |row| {
                    Ok(StoredDelivery {
                        repository_id: row.get(0)?,
                        branch: row.get(1)?,
                        pr_number: row
                            .get::<_, Option<i64>>(2)?
                            .and_then(|value| u64::try_from(value).ok()),
                        candidate_sha: row.get(3)?,
                        head_sha: row.get(4)?,
                        state: row.get(5)?,
                        detail: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        Ok(Some(DeliveryRecord {
            task_id: task_id.to_owned(),
            repository_id: stored.repository_id,
            branch: stored.branch,
            pr_number: stored.pr_number,
            candidate_sha: stored.candidate_sha,
            head_sha: stored.head_sha,
            state: stored.state,
            detail: stored.detail,
            reviews: self.delivery_reviews(task_id)?,
            decision: self.latest_decision(task_id)?,
            pending_decision: self.pending_decision(task_id)?,
        }))
    }

    fn find_repository(&self, id: &str) -> Result<Option<RepositoryRecord>> {
        self.connection
            .query_row(
                "SELECT id, path, writer_identity, owner, name, base_branch
                 FROM repositories WHERE id = ?1",
                [id],
                repository_from_row,
            )
            .optional()
            .map_err(Error::from)
    }
}

#[derive(Debug, Clone)]
pub struct ActivationRow {
    pub id: i64,
    pub task_id: String,
    pub repository_id: String,
    pub state: String,
    pub terminal_name: String,
    pub owner_key: String,
    pub worktree_path: String,
    pub brief_path: String,
    pub candidate_sha: Option<String>,
    pub failure: Option<String>,
    pub purpose: String,
    pub source_sha: Option<String>,
    pub review_id: Option<i64>,
}

struct StoredTask {
    id: String,
    repository_id: String,
    base_sha: String,
    instructions: String,
    acceptance: String,
    authorization: String,
}

struct StoredDelivery {
    repository_id: String,
    branch: String,
    pr_number: Option<u64>,
    candidate_sha: Option<String>,
    head_sha: Option<String>,
    state: String,
    detail: Option<String>,
}

fn decision_from_row(row: &Row<'_>) -> rusqlite::Result<DeliveryDecisionRecord> {
    Ok(DeliveryDecisionRecord {
        sha: row.get(0)?,
        review_id: row.get(1)?,
        decision: row.get(2)?,
        rationale: row.get(3)?,
    })
}

fn ensure_lease_activation_column(connection: &Connection) -> Result<()> {
    ensure_column(
        connection,
        "writer_leases",
        "activation_id",
        "ALTER TABLE writer_leases ADD COLUMN activation_id INTEGER",
    )
}

fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    migration: &str,
) -> Result<()> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|existing| existing == column) {
        connection.execute_batch(migration)?;
    }
    Ok(())
}

fn ensure_task_authorization_column(connection: &Connection) -> Result<()> {
    if !table_has_column(connection, "tasks", "authorization")? {
        connection.execute_batch(
            "ALTER TABLE tasks ADD COLUMN authorization TEXT NOT NULL DEFAULT '{\"merge\":false}'",
        )?;
    }
    Ok(())
}

fn ensure_activation_round_columns(connection: &Connection) -> Result<()> {
    if !table_has_column(connection, "activations", "purpose")? {
        connection.execute_batch(
            "ALTER TABLE activations ADD COLUMN purpose TEXT NOT NULL DEFAULT 'implementation'",
        )?;
    }
    if !table_has_column(connection, "activations", "source_sha")? {
        connection.execute_batch("ALTER TABLE activations ADD COLUMN source_sha TEXT")?;
    }
    if !table_has_column(connection, "activations", "review_id")? {
        connection.execute_batch("ALTER TABLE activations ADD COLUMN review_id INTEGER")?;
    }
    Ok(())
}

fn table_has_column(connection: &Connection, table: &str, name: &str) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(columns.iter().any(|column| column == name))
}

fn fill_optional(
    field: &str,
    existing: Option<String>,
    supplied: Option<String>,
) -> Result<Option<String>> {
    match (existing, supplied) {
        (None, supplied) => Ok(supplied),
        (Some(existing), None) => Ok(Some(existing)),
        (Some(existing), Some(supplied)) if existing == supplied => Ok(Some(existing)),
        (Some(existing), Some(supplied)) => Err(Error::Conflict(format!(
            "repository {field} is already '{existing}' and cannot change to '{supplied}'"
        ))),
    }
}

fn repository_from_row(row: &Row<'_>) -> rusqlite::Result<RepositoryRecord> {
    Ok(RepositoryRecord {
        id: row.get(0)?,
        path: row.get(1)?,
        writer_identity: row.get(2)?,
        owner: row.get(3)?,
        name: row.get(4)?,
        base_branch: row.get(5)?,
    })
}

fn activation_row_from_row(row: &Row<'_>) -> rusqlite::Result<ActivationRow> {
    Ok(ActivationRow {
        id: row.get(0)?,
        task_id: row.get(1)?,
        repository_id: row.get(2)?,
        state: row.get(3)?,
        terminal_name: row.get(4)?,
        owner_key: row.get(5)?,
        worktree_path: row.get(6)?,
        brief_path: row.get(7)?,
        candidate_sha: row.get(8)?,
        failure: row.get(9)?,
        purpose: row.get(10)?,
        source_sha: row.get(11)?,
        review_id: row.get(12)?,
    })
}

fn aliases_legacy_database(database: &Path, legacy: &Path) -> Result<bool> {
    if !database.try_exists()? || !legacy.try_exists()? {
        return Ok(false);
    }
    same_file(database, legacy)
}

#[cfg(unix)]
fn same_file(left: &Path, right: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let left = fs::metadata(left)?;
    let right = fs::metadata(right)?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(not(unix))]
fn same_file(left: &Path, right: &Path) -> Result<bool> {
    Ok(fs::canonicalize(left)? == fs::canonicalize(right)?)
}
