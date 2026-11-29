use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use tempfile::TempDir;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER_SHA: &str = "89abcdef0123456789abcdef0123456789abcdef";

struct Harness {
    temporary: TempDir,
    database: PathBuf,
    repositories: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let temporary = TempDir::new().expect("temp dir");
        let database = temporary.path().join("state/usine-v2/usine-v2.sqlite3");
        let repositories = temporary.path().join("repos");
        fs::create_dir_all(&repositories).expect("repository root");
        Self {
            temporary,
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
        command.arg("--db").arg(&self.database);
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
fn keeps_the_typescript_database_untouched_and_uses_a_separate_default_file() {
    let harness = Harness::new();
    let legacy_directory = harness.root().join("legacy-state");
    fs::create_dir_all(&legacy_directory).expect("legacy state");
    let legacy_database = legacy_directory.join("usine.sqlite");
    {
        let connection = Connection::open(&legacy_database).expect("legacy database");
        connection
            .execute_batch(
                "CREATE TABLE tasks (id TEXT PRIMARY KEY);\
                 INSERT INTO tasks (id) VALUES ('legacy-task');",
            )
            .expect("legacy schema");
    }
    let legacy_before = fs::read(&legacy_database).expect("legacy bytes");
    let legacy_mode = journal_mode(&legacy_database);
    let state_home = harness.root().join("xdg-state");

    let list = Command::new(env!("CARGO_BIN_EXE_usine"))
        .env("XDG_STATE_HOME", &state_home)
        .env("USINE_STATE_DIR", &legacy_directory)
        .env_remove("USINE_V2_DB")
        .args(["--json", "repository", "list"])
        .output()
        .expect("run usine");
    assert_success(&list);
    assert_eq!(stdout_json(&list), json!([]));

    let rust_database = state_home.join("usine-v2/usine-v2.sqlite3");
    assert!(rust_database.is_file());
    assert_ne!(rust_database, legacy_database);
    assert_eq!(
        fs::read(&legacy_database).expect("legacy bytes after"),
        legacy_before
    );

    let explicit_legacy = Command::new(env!("CARGO_BIN_EXE_usine"))
        .arg("--db")
        .arg(&legacy_database)
        .args(["repository", "list"])
        .output()
        .expect("run usine");
    assert_failure_code(&explicit_legacy, "legacy_database_path");
    assert_eq!(
        fs::read(&legacy_database).expect("legacy bytes after refusal"),
        legacy_before
    );
    assert_eq!(journal_mode(&legacy_database), legacy_mode);
}

#[cfg(unix)]
#[test]
fn refuses_a_symlink_alias_to_the_legacy_database_without_modifying_it() {
    let harness = Harness::new();
    let legacy_directory = harness.root().join("legacy-state");
    fs::create_dir_all(&legacy_directory).expect("legacy state");
    let legacy_database = legacy_directory.join("usine.sqlite");
    {
        let connection = Connection::open(&legacy_database).expect("legacy database");
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .expect("legacy journal mode");
        connection
            .execute_batch(
                "CREATE TABLE tasks (id TEXT PRIMARY KEY);\
                 INSERT INTO tasks (id) VALUES ('legacy-task');",
            )
            .expect("legacy schema");
    }
    let legacy_before = fs::read(&legacy_database).expect("legacy bytes");
    let legacy_mode = journal_mode(&legacy_database);
    assert_eq!(legacy_mode, "wal");

    let alias = harness.root().join("alias.sqlite3");
    std::os::unix::fs::symlink(Path::new("legacy-state/usine.sqlite"), &alias)
        .expect("legacy symlink");
    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .arg("--db")
        .arg(&alias)
        .args(["repository", "list"])
        .output()
        .expect("run usine");
    assert_failure_code(&output, "legacy_database_path");
    assert_eq!(
        fs::read(&legacy_database).expect("legacy bytes after refusal"),
        legacy_before
    );
    assert_eq!(journal_mode(&legacy_database), legacy_mode);
    assert!(
        fs::symlink_metadata(&alias)
            .expect("alias metadata")
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn refuses_a_dangling_database_symlink_without_creating_its_target() {
    let harness = Harness::new();
    let target = harness.root().join("missing/usine-v2.sqlite3");
    let alias = harness.root().join("dangling.sqlite3");
    std::os::unix::fs::symlink(Path::new("missing/usine-v2.sqlite3"), &alias)
        .expect("dangling symlink");

    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .arg("--db")
        .arg(&alias)
        .args(["repository", "list"])
        .output()
        .expect("run usine");
    assert_failure_code(&output, "io_error");
    assert!(!target.exists());
    assert!(!target.parent().expect("target parent").exists());
    assert!(
        fs::symlink_metadata(&alias)
            .expect("alias metadata")
            .file_type()
            .is_symlink()
    );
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
    fs::create_dir_all(harness.database.parent().unwrap()).expect("database parent");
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
fn refuses_an_unmarked_wip_database() {
    let harness = Harness::new();
    assert_success(&harness.run(&["repository", "list"]));
    {
        let connection = Connection::open(&harness.database).expect("wip database");
        connection
            .pragma_update(None, "application_id", 0)
            .expect("clear application id");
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
fn usine_v2_db_selects_the_database_and_refuses_the_legacy_environment_value() {
    let harness = Harness::new();
    let selected = harness.root().join("selected/usine-v2.sqlite3");
    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .env("USINE_V2_DB", &selected)
        .env_remove("XDG_STATE_HOME")
        .args(["--json", "repository", "list"])
        .output()
        .expect("run usine");
    assert_success(&output);
    assert!(selected.is_file());

    let legacy = harness.root().join("legacy/usine.sqlite");
    fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("legacy directory");
    fs::write(&legacy, b"legacy-bytes").expect("legacy bytes");
    let before = fs::read(&legacy).expect("legacy bytes");
    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .env("USINE_V2_DB", &legacy)
        .args(["repository", "list"])
        .output()
        .expect("run usine");
    assert_failure_code(&output, "legacy_database_path");
    assert_eq!(fs::read(&legacy).expect("legacy bytes after"), before);
}

#[test]
fn concurrent_first_opens_initialize_one_schema() {
    const CONTENDERS: usize = 8;
    let harness = Harness::new();
    let path = harness.database.clone();
    let barrier = Arc::new(Barrier::new(CONTENDERS));
    let mut workers = Vec::new();
    for _ in 0..CONTENDERS {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            usine::db::open(&path).map(|connection| {
                let version: i64 = connection
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .expect("schema version");
                version
            })
        }));
    }
    for worker in workers {
        assert_eq!(worker.join().expect("worker").expect("open"), 1);
    }
}

#[test]
fn concurrent_admissions_produce_exactly_one_writer() {
    const CONTENDERS: usize = 8;
    let harness = Harness::new();
    let path = harness.database.clone();
    let repository = harness.repository_path("alpha");
    {
        let mut connection = usine::db::open(&path).expect("database");
        let registration = usine::model::RegistrationInput {
            id: "alpha".to_owned(),
            path: repository.to_str().expect("utf-8").to_owned(),
            owner: "acme".to_owned(),
            name: "alpha".to_owned(),
            base_branch: "main".to_owned(),
        };
        usine::store::register_repository(&mut connection, &registration).expect("registration");
    }

    let barrier = Arc::new(Barrier::new(CONTENDERS));
    let mut workers = Vec::new();
    for index in 0..CONTENDERS {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            let contract = usine::model::TaskContract {
                id: format!("task-{index}"),
                repository_id: "alpha".to_owned(),
                base_sha: SHA.to_owned(),
                instructions: "Implement the requested change.".to_owned(),
                acceptance: vec!["The build passes".to_owned()],
                non_goals: Vec::new(),
            };
            let mut connection = usine::db::open(&path).expect("database");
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

    let connection = usine::db::open(&path).expect("database");
    let tasks = usine::store::list_tasks(&connection).expect("tasks");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task.id, winners[0]);
    assert_eq!(tasks[0].lease.as_ref().expect("lease").task_id, winners[0]);
}
