use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};

use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use tempfile::TempDir;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_SHA: &str = "89abcdef0123456789abcdef0123456789abcdef";

struct Harness {
    temporary: TempDir,
    state_dir: PathBuf,
    database: PathBuf,
    repositories: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let temporary = TempDir::new().expect("temp dir");
        let state_dir = temporary.path().join("state");
        let database = usine::db::database_path(&state_dir);
        let repositories = temporary.path().join("repos");
        fs::create_dir_all(&state_dir).expect("state directory");
        fs::create_dir_all(&repositories).expect("repository root");
        Self {
            temporary,
            state_dir,
            database,
            repositories,
        }
    }

    fn root(&self) -> &Path {
        self.temporary.path()
    }

    fn repository_path(&self, name: &str) -> PathBuf {
        let path = self.repositories.join(name);
        fs::create_dir_all(&path).expect("repository directory");
        path
    }

    fn write_document(&self, name: &str, value: &Value) -> PathBuf {
        let path = self.temporary.path().join(name);
        fs::write(&path, serde_json::to_vec_pretty(value).expect("json")).expect("write document");
        path
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_usine"));
        command.arg("--state-dir").arg(&self.state_dir);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.cli().args(arguments).output().expect("run usine")
    }

    fn register_json(&self, id: &str, path: &Path, name: &str) -> Output {
        let document = self.write_document(
            name,
            &json!({
                "id": id,
                "path": path,
                "owner": "acme",
                "name": id,
                "baseBranch": "main"
            }),
        );
        let document = document.to_str().expect("utf-8 path");
        self.run(&["--json", "repository", "register", document])
    }

    fn register(&self, id: &str, path: &Path) {
        let output = self.register_json(id, path, &format!("{id}.json"));
        assert_success(&output);
    }

    fn submit_json(&self, contract: &Value, name: &str) -> Output {
        let document = self.write_document(name, contract);
        let document = document.to_str().expect("utf-8 path");
        self.run(&["--json", "task", "submit", document])
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure_code(output: &Output, code: &str) {
    assert!(!output.status.success(), "command unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let human = format!("error[{code}]");
    let json = format!("\"code\":\"{code}\"");
    assert!(
        stderr.contains(&human) || stderr.contains(&json),
        "expected code {code} in stderr: {stderr}"
    );
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("json stdout")
}

fn journal_mode(path: &Path) -> String {
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("read database");
    connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode")
}

fn create_legacy_database(path: &Path, wal: bool) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("legacy parent");
    }
    let connection = Connection::open(path).expect("legacy database");
    if wal {
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .expect("legacy journal mode");
    }
    connection
        .execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY);\
             INSERT INTO tasks (id) VALUES ('legacy-task');",
        )
        .expect("legacy schema");
}

fn contract(repository_id: &str, task_id: &str, base_sha: &str) -> Value {
    json!({
        "id": task_id,
        "repositoryId": repository_id,
        "baseSha": base_sha,
        "instructions": "Implement the requested change.",
        "acceptance": ["The build passes"],
        "nonGoals": ["No deployment"]
    })
}

#[test]
fn registers_views_and_admits_one_task_with_a_durable_lease() {
    let harness = Harness::new();
    let path = harness.repository_path("alpha");
    let output = harness.register_json("alpha", &path, "alpha.json");
    assert_success(&output);
    let registered = stdout_json(&output);
    assert_eq!(registered["id"], "alpha");
    assert_eq!(
        registered["path"],
        fs::canonicalize(&path).unwrap().to_str().unwrap()
    );
    assert!(registered["activeTaskId"].is_null());

    let list = harness.run(&["--json", "repository", "list"]);
    assert_success(&list);
    assert_eq!(stdout_json(&list).as_array().unwrap().len(), 1);

    let get = harness.run(&["--json", "repository", "get", "alpha"]);
    assert_success(&get);
    assert_eq!(stdout_json(&get)["owner"], "acme");

    let admitted = harness.submit_json(&contract("alpha", "task-1", SHA), "task-1.json");
    assert_success(&admitted);
    let admitted = stdout_json(&admitted);
    assert_eq!(admitted["id"], "task-1");
    assert_eq!(admitted["status"], "admitted");
    assert_eq!(admitted["baseSha"], SHA);
    assert_eq!(admitted["lease"]["repositoryId"], "alpha");
    assert_eq!(admitted["lease"]["taskId"], "task-1");

    let repository = harness.run(&["--json", "repository", "get", "alpha"]);
    assert_success(&repository);
    assert_eq!(stdout_json(&repository)["activeTaskId"], "task-1");

    let task = harness.run(&["--json", "task", "get", "task-1"]);
    assert_success(&task);
    assert_eq!(
        stdout_json(&task)["instructions"],
        "Implement the requested change."
    );

    let tasks = harness.run(&["--json", "task", "list"]);
    assert_success(&tasks);
    assert_eq!(stdout_json(&tasks).as_array().unwrap().len(), 1);
}

#[test]
fn rejects_every_non_exact_base_sha_without_creating_a_task() {
    let harness = Harness::new();
    harness.register("alpha", &harness.repository_path("alpha"));

    let invalid = [
        SHA.to_uppercase(),
        SHA[..39].to_owned(),
        format!("{SHA}0"),
        "0123456789abcdef0123456789abcdef0123456g".to_owned(),
        "0123456789abcdef0123456789abcdef0123456".to_owned(),
        String::new(),
    ];

    for (index, sha) in invalid.iter().enumerate() {
        let output = harness.submit_json(
            &contract("alpha", &format!("task-{index}"), sha),
            &format!("invalid-{index}.json"),
        );
        assert_failure_code(&output, "invalid_task_contract");
    }

    let tasks = harness.run(&["--json", "task", "list"]);
    assert_success(&tasks);
    assert_eq!(stdout_json(&tasks), json!([]));
}

#[test]
fn enforces_one_writer_per_repository_and_keeps_admission_idempotent() {
    let harness = Harness::new();
    harness.register("alpha", &harness.repository_path("alpha"));
    harness.register("beta", &harness.repository_path("beta"));

    let first = harness.submit_json(&contract("alpha", "task-1", SHA), "first.json");
    assert_success(&first);
    let first = stdout_json(&first);

    let repeated = harness.submit_json(&contract("alpha", "task-1", SHA), "first-again.json");
    assert_success(&repeated);
    let repeated = stdout_json(&repeated);
    assert_eq!(repeated["admittedAtMs"], first["admittedAtMs"]);

    let busy = harness.submit_json(&contract("alpha", "task-2", OTHER_SHA), "second.json");
    assert_failure_code(&busy, "repository_busy");

    let other_repository = harness.submit_json(&contract("beta", "task-3", SHA), "third.json");
    assert_success(&other_repository);

    let conflicting = harness.submit_json(&contract("alpha", "task-1", OTHER_SHA), "conflict.json");
    assert_failure_code(&conflicting, "task_conflict");

    let tasks = harness.run(&["--json", "task", "list"]);
    assert_success(&tasks);
    assert_eq!(stdout_json(&tasks).as_array().unwrap().len(), 2);
}

#[test]
fn rejects_unknown_repositories_and_invalid_registrations() {
    let harness = Harness::new();
    let unknown = harness.submit_json(&contract("missing", "task-1", SHA), "unknown.json");
    assert_failure_code(&unknown, "repository_not_found");

    let missing_path = harness.temporary.path().join("not-there");
    let output = harness.register_json("alpha", &missing_path, "missing.json");
    assert_failure_code(&output, "io_error");

    harness.register("alpha", &harness.repository_path("alpha"));
    let conflicting =
        harness.register_json("alpha", &harness.repository_path("other"), "same.json");
    assert_failure_code(&conflicting, "repository_conflict");
}

#[test]
fn keeps_a_legacy_database_beside_the_fixed_explicit_state_file_untouched() {
    let harness = Harness::new();
    let legacy = harness.state_dir.join("usine.sqlite");
    create_legacy_database(&legacy, true);
    let legacy_before = fs::read(&legacy).expect("legacy bytes");
    let legacy_mode = journal_mode(&legacy);

    let list = harness.run(&["--json", "repository", "list"]);
    assert_success(&list);
    assert_eq!(stdout_json(&list), json!([]));

    assert!(harness.database.is_file());
    assert_ne!(harness.database, legacy);
    assert_eq!(
        fs::read(&legacy).expect("legacy bytes after"),
        legacy_before
    );
    assert_eq!(journal_mode(&legacy), legacy_mode);
}

#[test]
fn keeps_a_legacy_database_beside_the_fixed_default_state_file_untouched() {
    let temporary = TempDir::new().expect("temp dir");
    let xdg_state_home = temporary.path().join("xdg-state");
    let state_dir = xdg_state_home.join("usine");
    let legacy = state_dir.join("usine.sqlite");
    create_legacy_database(&legacy, true);
    let legacy_before = fs::read(&legacy).expect("legacy bytes");
    let legacy_mode = journal_mode(&legacy);

    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .env("XDG_STATE_HOME", &xdg_state_home)
        .env_remove("USINE_STATE_DIR")
        .args(["--json", "repository", "list"])
        .output()
        .expect("run usine");
    assert_success(&output);
    assert_eq!(stdout_json(&output), json!([]));

    let fixed = state_dir.join(usine::db::DATABASE_FILE);
    assert!(fixed.is_file());
    assert_eq!(
        fs::read(&legacy).expect("legacy bytes after"),
        legacy_before
    );
    assert_eq!(journal_mode(&legacy), legacy_mode);
}

#[test]
fn state_directory_environment_selects_the_fixed_file() {
    let temporary = TempDir::new().expect("temp dir");
    let state_dir = temporary.path().join("environment-state");
    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .env("USINE_STATE_DIR", &state_dir)
        .env_remove("XDG_STATE_HOME")
        .args(["--json", "repository", "list"])
        .output()
        .expect("run usine");
    assert_success(&output);
    assert!(state_dir.join(usine::db::DATABASE_FILE).is_file());
}

#[cfg(unix)]
#[test]
fn refuses_a_symlink_at_the_fixed_database_leaf() {
    let harness = Harness::new();
    let target = harness.root().join("other.sqlite3");
    fs::write(&target, b"other-bytes").expect("target bytes");
    let target_before = fs::read(&target).expect("target bytes");
    std::os::unix::fs::symlink(&target, &harness.database).expect("database symlink");

    let output = harness.run(&["repository", "list"]);
    assert_failure_code(&output, "database_leaf_symlink");
    assert_eq!(
        fs::read(&target).expect("target bytes after"),
        target_before
    );
    assert!(
        fs::symlink_metadata(&harness.database)
            .expect("leaf metadata")
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn refuses_a_dangling_symlink_at_the_fixed_database_leaf() {
    let harness = Harness::new();
    let target = harness.state_dir.join("missing/usine-v2.sqlite3");
    std::os::unix::fs::symlink(Path::new("missing/usine-v2.sqlite3"), &harness.database)
        .expect("dangling database symlink");

    let output = harness.run(&["repository", "list"]);
    assert_failure_code(&output, "database_leaf_symlink");
    assert!(!target.exists());
    assert!(!target.parent().expect("target parent").exists());
}

#[test]
fn clap_parse_errors_are_not_json() {
    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .args(["--json", "not-a-command"])
        .output()
        .expect("run usine");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.trim_start().starts_with('{'),
        "clap error must not look like a JSON result: {stderr}"
    );
}

#[test]
fn refuses_a_database_owned_by_another_schema() {
    let harness = Harness::new();
    {
        let connection = Connection::open(&harness.database).expect("foreign database");
        connection
            .execute_batch("CREATE TABLE foreign_facts (id TEXT PRIMARY KEY);")
            .expect("foreign schema");
    }
    let bytes_before = fs::read(&harness.database).expect("foreign bytes");
    let mode_before = journal_mode(&harness.database);
    assert_eq!(mode_before, "delete");

    let output = harness.run(&["repository", "list"]);
    assert_failure_code(&output, "unrecognized_database");
    assert_eq!(
        fs::read(&harness.database).expect("foreign bytes after refusal"),
        bytes_before
    );
    assert_eq!(journal_mode(&harness.database), mode_before);
}

#[test]
fn refuses_a_versioned_wip_schema() {
    let harness = Harness::new();
    {
        let connection = Connection::open(&harness.database).expect("wip database");
        connection
            .execute_batch(
                "PRAGMA user_version = 1;\
                 CREATE TABLE repositories (id TEXT);",
            )
            .expect("wip schema");
    }
    let bytes_before = fs::read(&harness.database).expect("wip bytes");
    let mode_before = journal_mode(&harness.database);

    let output = harness.run(&["repository", "list"]);
    assert_failure_code(&output, "unrecognized_database");
    assert_eq!(
        fs::read(&harness.database).expect("wip bytes after refusal"),
        bytes_before
    );
    assert_eq!(journal_mode(&harness.database), mode_before);
}

#[test]
fn refuses_a_newer_schema_version() {
    let harness = Harness::new();
    {
        let connection = Connection::open(&harness.database).expect("newer database");
        connection
            .pragma_update(None, "user_version", 4)
            .expect("newer schema version");
    }
    let bytes_before = fs::read(&harness.database).expect("newer bytes");
    let mode_before = journal_mode(&harness.database);

    let output = harness.run(&["repository", "list"]);
    assert_failure_code(&output, "database_version");
    assert_eq!(
        fs::read(&harness.database).expect("newer bytes after refusal"),
        bytes_before
    );
    assert_eq!(journal_mode(&harness.database), mode_before);
}

#[test]
fn hot_journal_helper() {
    let Some(database) = std::env::var_os("USINE_TEST_HOT_JOURNAL_DB") else {
        return;
    };
    let connection = Connection::open(database).expect("helper database");
    connection
        .execute_batch(
            "PRAGMA cache_size = 1;\
             BEGIN IMMEDIATE;\
             INSERT INTO repositories (id, path, owner, name, base_branch, registered_at_ms) \
             VALUES ('crashed', zeroblob(4000000), 'owner', 'name', 'main', 0);",
        )
        .expect("helper uncommitted write");
    std::process::exit(0);
}

#[test]
fn recovers_an_owned_database_after_an_interrupted_write() {
    let harness = Harness::new();
    assert_success(&harness.run(&["repository", "list"]));

    let helper = std::env::current_exe().expect("test binary");
    let output = Command::new(helper)
        .args(["--exact", "hot_journal_helper", "--nocapture"])
        .env("USINE_TEST_HOT_JOURNAL_DB", &harness.database)
        .output()
        .expect("run hot journal helper");
    assert!(
        output.status.success(),
        "helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut journal = harness.database.as_os_str().to_os_string();
    journal.push("-journal");
    let journal = PathBuf::from(journal);
    assert!(
        journal.is_file(),
        "the interrupted transaction must leave a hot journal"
    );
    let read_only_failed =
        match Connection::open_with_flags(&harness.database, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Err(_) => true,
            Ok(connection) => connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .is_err(),
        };
    assert!(
        read_only_failed,
        "a hot journal must make a read-only ownership probe fail"
    );

    let recovered = harness.run(&["--json", "repository", "list"]);
    assert_success(&recovered);
    assert_eq!(stdout_json(&recovered), json!([]));
    assert!(!journal.exists(), "SQLite must resolve the hot journal");

    let registered = harness.register_json(
        "alpha",
        &harness.repository_path("alpha"),
        "after-recovery.json",
    );
    assert_success(&registered);
}

#[test]
fn concurrent_first_opens_initialize_one_schema() {
    const CONTENDERS: usize = 8;
    let harness = Harness::new();
    let state_dir = harness.state_dir.clone();
    let barrier = Arc::new(Barrier::new(CONTENDERS));
    let mut workers = Vec::new();
    for _ in 0..CONTENDERS {
        let state_dir = state_dir.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            usine::db::open(&state_dir).map(|connection| {
                let version: i64 = connection
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .expect("schema version");
                version
            })
        }));
    }
    for worker in workers {
        assert_eq!(worker.join().expect("worker").expect("open"), 3);
    }
}

#[test]
fn rejects_acceptance_checks_without_a_project_check() {
    let harness = Harness::new();
    let repository = harness.repository_path("alpha");
    let document = harness.write_document(
        "acceptance-only.json",
        &json!({
            "id": "alpha",
            "path": repository,
            "owner": "acme",
            "name": "alpha",
            "baseBranch": "main",
            "acceptanceChecks": [{
                "id": "only",
                "command": "true",
                "timeoutMs": 1000
            }]
        }),
    );
    let output = harness.run(&[
        "--json",
        "repository",
        "register",
        document.to_str().expect("registration path"),
    ]);
    assert_failure_code(&output, "invalid_registration");
}

#[test]
fn upgrades_an_r1_1_database_and_allows_one_initial_check_configuration() {
    let harness = Harness::new();
    let repository = harness.repository_path("alpha");
    let canonical = fs::canonicalize(&repository).expect("canonical repository");
    let canonical_text = canonical.to_str().expect("utf-8 path");
    {
        let connection = Connection::open(&harness.database).expect("r1-1 database");
        connection
            .execute_batch(
                "CREATE TABLE repositories (\
                     id TEXT PRIMARY KEY,\
                     path TEXT NOT NULL UNIQUE,\
                     owner TEXT NOT NULL,\
                     name TEXT NOT NULL,\
                     base_branch TEXT NOT NULL,\
                     registered_at_ms INTEGER NOT NULL\
                 );\
                 CREATE TABLE tasks (\
                     id TEXT PRIMARY KEY,\
                     repository_id TEXT NOT NULL REFERENCES repositories(id),\
                     base_sha TEXT NOT NULL,\
                     contract_json TEXT NOT NULL,\
                     status TEXT NOT NULL,\
                     admitted_at_ms INTEGER NOT NULL\
                 );\
                 CREATE TABLE repository_leases (\
                     repository_id TEXT PRIMARY KEY REFERENCES repositories(id),\
                     task_id TEXT NOT NULL UNIQUE REFERENCES tasks(id),\
                     acquired_at_ms INTEGER NOT NULL\
                 );\
                 CREATE INDEX tasks_by_repository ON tasks(repository_id);",
            )
            .expect("r1-1 schema");
        connection
            .execute(
                "INSERT INTO repositories \
                     (id, path, owner, name, base_branch, registered_at_ms) \
                     VALUES ('alpha', ?1, 'acme', 'alpha', 'main', 1)",
                params![canonical_text],
            )
            .expect("r1-1 repository");
        connection
            .pragma_update(None, "user_version", 1)
            .expect("r1-1 version");
    }

    let output = harness.run(&["--json", "repository", "list"]);
    assert_success(&output);
    let repositories = stdout_json(&output);
    assert_eq!(repositories[0]["id"], "alpha");
    assert!(repositories[0]["projectCheck"].is_null());
    assert_eq!(repositories[0]["acceptanceChecks"], json!([]));
    let registered_at_ms = repositories[0]["registeredAtMs"].clone();

    let configured_document = harness.write_document(
        "configure.json",
        &json!({
            "id": "alpha",
            "path": canonical_text,
            "owner": "acme",
            "name": "alpha",
            "baseBranch": "main",
            "projectCheck": {
                "command": "test -f configured",
                "timeoutMs": 1000
            },
            "acceptanceChecks": [{
                "id": "configured",
                "command": "test -f configured",
                "timeoutMs": 1000
            }]
        }),
    );
    let output = harness.run(&[
        "--json",
        "repository",
        "register",
        configured_document.to_str().expect("configured path"),
    ]);
    assert_success(&output);
    let configured = stdout_json(&output);
    assert_eq!(configured["projectCheck"]["command"], "test -f configured");
    assert_eq!(configured["acceptanceChecks"][0]["id"], "configured");
    assert_eq!(configured["path"], canonical_text);
    assert_eq!(configured["registeredAtMs"], registered_at_ms);

    let repeated = harness.run(&[
        "--json",
        "repository",
        "register",
        configured_document.to_str().expect("configured path"),
    ]);
    assert_success(&repeated);
    assert_eq!(
        stdout_json(&repeated)["projectCheck"]["command"],
        "test -f configured"
    );

    let changed = harness.write_document(
        "changed.json",
        &json!({
            "id": "alpha",
            "path": canonical_text,
            "owner": "acme",
            "name": "alpha",
            "baseBranch": "main",
            "projectCheck": {
                "command": "test -f changed",
                "timeoutMs": 1000
            },
            "acceptanceChecks": []
        }),
    );
    let output = harness.run(&[
        "--json",
        "repository",
        "register",
        changed.to_str().expect("changed path"),
    ]);
    assert_failure_code(&output, "repository_conflict");

    let cleared = harness.write_document(
        "cleared.json",
        &json!({
            "id": "alpha",
            "path": canonical_text,
            "owner": "acme",
            "name": "alpha",
            "baseBranch": "main"
        }),
    );
    let output = harness.run(&[
        "--json",
        "repository",
        "register",
        cleared.to_str().expect("cleared path"),
    ]);
    assert_failure_code(&output, "repository_conflict");

    let connection = Connection::open(&harness.database).expect("upgraded database");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("schema version");
    assert_eq!(version, 3);
    for table in ["task_activations", "task_deliveries", "review_decisions"] {
        let found: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .expect("owned table");
        assert_eq!(found, 1, "{table} must exist after upgrade");
    }
}

#[test]
fn concurrent_admissions_produce_exactly_one_writer() {
    const CONTENDERS: usize = 8;
    let harness = Harness::new();
    let state_dir = harness.state_dir.clone();
    let repository = harness.repository_path("alpha");
    {
        let mut connection = usine::db::open(&state_dir).expect("database");
        let registration = usine::model::RegistrationInput {
            id: "alpha".to_owned(),
            path: repository.to_str().expect("utf-8").to_owned(),
            owner: "acme".to_owned(),
            name: "alpha".to_owned(),
            base_branch: "main".to_owned(),
            project_check: None,
            acceptance_checks: Vec::new(),
            trusted_reviewers: Vec::new(),
            pipeline_checks: Vec::new(),
            merge_method: usine::model::default_merge_method(),
        };
        usine::store::register_repository(&mut connection, &registration).expect("registration");
    }

    let barrier = Arc::new(Barrier::new(CONTENDERS));
    let mut workers = Vec::new();
    for index in 0..CONTENDERS {
        let state_dir = state_dir.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            let contract = usine::model::TaskContract {
                id: format!("task-{index}"),
                repository_id: "alpha".to_owned(),
                base_sha: SHA.to_owned(),
                instructions: "Implement the requested change.".to_owned(),
                acceptance: vec!["The build passes".to_owned()],
                non_goals: Vec::new(),
                authorization: usine::model::TaskAuthorization::default(),
            };
            let mut connection = usine::db::open(&state_dir).expect("database");
            barrier.wait();
            usine::store::admit_task(&mut connection, &contract).map(|outcome| outcome.task.task.id)
        }));
    }

    let mut winners = Vec::new();
    let mut busy = 0;
    for worker in workers {
        match worker.join().expect("worker") {
            Ok(task_id) => winners.push(task_id),
            Err(error) => {
                assert_eq!(error.code(), "repository_busy");
                busy += 1;
            }
        }
    }
    assert_eq!(winners.len(), 1, "exactly one writer must win");
    assert_eq!(busy, CONTENDERS - 1);

    let connection = usine::db::open(&state_dir).expect("database");
    let tasks = usine::store::list_tasks(&connection).expect("tasks");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task.id, winners[0]);
    assert_eq!(tasks[0].lease.as_ref().expect("lease").task_id, winners[0]);
}
