use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;
use usine::{DATABASE_FILE_NAME, LEGACY_DATABASE_FILE_NAME};

const VALID_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct Fixture {
    _temporary: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let root = temporary.path().to_path_buf();
        let state = root.join("state");
        Self {
            _temporary: temporary,
            root,
            state,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn text<'a>(&self, path: &'a Path) -> &'a str {
        path.to_str().expect("UTF-8 test path")
    }

    fn repository(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(&path).expect("repository directory");
        run_git(&path, &["init", "-q"]);
        fs::write(path.join("README.md"), "fixture\n").expect("fixture file");
        run_git(&path, &["add", "."]);
        run_git_with_identity(&path, &["commit", "-q", "-m", "fixture"]);
        path
    }

    fn worktree(&self, repository: &Path, name: &str) -> PathBuf {
        let path = self.path(name);
        run_git(
            repository,
            &["worktree", "add", "-q", self.text(&path), "-b", name],
        );
        path
    }

    fn json_file(&self, name: &str, value: &Value) -> PathBuf {
        let path = self.path(name);
        fs::write(
            &path,
            serde_json::to_vec_pretty(value).expect("JSON fixture"),
        )
        .expect("JSON fixture file");
        path
    }

    fn registration(&self, id: &str, path: &Path) -> PathBuf {
        self.json_file(
            &format!("{id}.registration.json"),
            &json!({"id": id, "path": self.text(path)}),
        )
    }

    fn task(&self, id: &str, repository_id: &str, acceptance: Value) -> PathBuf {
        self.json_file(
            &format!("{id}.contract.json"),
            &json!({
                "id": id,
                "repositoryId": repository_id,
                "baseSha": VALID_SHA,
                "instructions": "Implement the accepted behavior.",
                "acceptance": acceptance,
            }),
        )
    }

    fn usine(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_usine"))
            .arg("--state-dir")
            .arg(&self.state)
            .args(arguments)
            .output()
            .expect("run usine")
    }

    fn register(&self, id: &str, path: &Path) -> Value {
        let registration = self.registration(id, path);
        success(self.usine(&["repository", "register", self.text(&registration)]))
    }

    fn admit(&self, id: &str, repository_id: &str, acceptance: Value) -> Value {
        let contract = self.task(id, repository_id, acceptance);
        success(self.usine(&["task", "submit", self.text(&contract)]))
    }
}

fn run_git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_git_with_identity(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .arg("-c")
        .arg("user.name=Usine Test")
        .arg("-c")
        .arg("user.email=usine-test@example.invalid")
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "usine failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

fn failure(output: Output) -> String {
    assert!(
        !output.status.success(),
        "usine unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn create_legacy_database(path: &Path) {
    let connection = rusqlite::Connection::open(path).expect("legacy database");
    connection
        .execute_batch(
            "CREATE TABLE legacy_records (id TEXT PRIMARY KEY);
             INSERT INTO legacy_records (id) VALUES ('keep');",
        )
        .expect("legacy schema");
}

fn table_names(path: &Path) -> Vec<String> {
    let connection = rusqlite::Connection::open(path).expect("read database");
    let mut statement = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .expect("table query");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("table rows")
        .map(|row| row.expect("table name"))
        .collect()
}

#[test]
fn registers_and_reads_a_local_repository_without_github_fields() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    let canonical = fs::canonicalize(&repository).expect("canonical repository path");

    let registered = fixture.register("repo-main", &repository);
    assert_eq!(registered["id"].as_str(), Some("repo-main"));
    assert_eq!(registered["path"].as_str(), canonical.to_str());
    assert!(registered["writerIdentity"].as_str().is_some());
    assert!(registered.get("owner").is_none());
    assert!(registered.get("name").is_none());
    assert!(registered.get("baseBranch").is_none());

    let read = success(fixture.usine(&["repository", "get", "repo-main"]));
    assert_eq!(read, registered);
    assert!(fixture.state.join(DATABASE_FILE_NAME).exists());
}

#[test]
fn keeps_optional_github_delivery_fields_when_supplied() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    let registration = fixture.json_file(
        "delivery.json",
        &json!({
            "id": "repo-delivery",
            "path": fixture.text(&repository),
            "owner": "acme",
            "name": "project",
            "baseBranch": "main",
        }),
    );

    let registered =
        success(fixture.usine(&["repository", "register", fixture.text(&registration)]));
    assert_eq!(registered["owner"].as_str(), Some("acme"));
    assert_eq!(registered["name"].as_str(), Some("project"));
    assert_eq!(registered["baseBranch"].as_str(), Some("main"));
    assert_eq!(
        success(fixture.usine(&["repository", "get", "repo-delivery"])),
        registered
    );
}

#[test]
fn fills_missing_github_coordinates_without_changing_repository_identity() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    let local = fixture.register("repo-delivery", &repository);
    assert!(local.get("owner").is_none());
    assert!(local.get("name").is_none());
    assert!(local.get("baseBranch").is_none());
    let canonical = local["path"].clone();
    let writer_identity = local["writerIdentity"].clone();

    let filled = fixture.json_file(
        "filled.json",
        &json!({
            "id": "repo-delivery",
            "path": canonical,
            "owner": "acme",
            "name": "project",
            "baseBranch": "main",
        }),
    );
    let filled = success(fixture.usine(&["repository", "register", fixture.text(&filled)]));
    assert_eq!(filled["id"].as_str(), Some("repo-delivery"));
    assert_eq!(filled["path"], canonical);
    assert_eq!(filled["writerIdentity"], writer_identity);
    assert_eq!(filled["owner"].as_str(), Some("acme"));
    assert_eq!(filled["name"].as_str(), Some("project"));
    assert_eq!(filled["baseBranch"].as_str(), Some("main"));

    let again = fixture.registration("repo-delivery", &repository);
    let still = success(fixture.usine(&["repository", "register", fixture.text(&again)]));
    assert_eq!(still, filled);

    let conflicting = fixture.json_file(
        "conflicting.json",
        &json!({
            "id": "repo-delivery",
            "path": canonical,
            "owner": "other",
            "name": "project",
            "baseBranch": "main",
        }),
    );
    let error = failure(fixture.usine(&["repository", "register", fixture.text(&conflicting)]));
    assert!(error.contains("owner is already 'acme'"), "{error}");
}

#[test]
fn rejects_paths_that_are_not_git_worktrees() {
    let fixture = Fixture::new();
    let directory = fixture.path("plain");
    fs::create_dir_all(&directory).expect("plain directory");
    let registration = fixture.registration("plain", &directory);

    let error = failure(fixture.usine(&["repository", "register", fixture.text(&registration)]));
    assert!(error.contains("not a local Git worktree"), "{error}");
    assert!(!failure(fixture.usine(&["repository", "get", "plain"])).is_empty());
}

#[test]
fn leaves_the_legacy_typescript_database_untouched() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    fs::create_dir_all(&fixture.state).expect("state directory");
    let legacy = fixture.state.join(LEGACY_DATABASE_FILE_NAME);
    fs::write(&legacy, b"legacy-typescript-database").expect("legacy database");

    fixture.register("repo-main", &repository);

    assert_eq!(
        fs::read(&legacy).expect("legacy database remains"),
        b"legacy-typescript-database"
    );
    assert!(fixture.state.join(DATABASE_FILE_NAME).exists());
}

#[cfg(unix)]
#[test]
fn refuses_symlink_and_hard_link_aliases_to_the_legacy_database() {
    for alias in ["symlink", "hardlink"] {
        let fixture = Fixture::new();
        fs::create_dir_all(&fixture.state).expect("state directory");
        let legacy = fixture.state.join(LEGACY_DATABASE_FILE_NAME);
        create_legacy_database(&legacy);
        let before = table_names(&legacy);
        let database = fixture.state.join(DATABASE_FILE_NAME);
        match alias {
            "symlink" => std::os::unix::fs::symlink(&legacy, &database).expect("database symlink"),
            "hardlink" => fs::hard_link(&legacy, &database).expect("database hard link"),
            unexpected => panic!("unexpected alias kind {unexpected}"),
        }

        let error = failure(fixture.usine(&["task", "get", "missing"]));
        assert!(
            error.contains("same file as the legacy TypeScript database"),
            "{alias}: {error}"
        );
        let after = table_names(&legacy);
        assert_eq!(after, before, "{alias}");
        assert!(!after.contains(&"writer_leases".to_owned()), "{alias}");
    }
}

#[cfg(unix)]
#[test]
fn refuses_a_dangling_symlink_to_the_legacy_database() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.state).expect("state directory");
    let legacy = fixture.state.join(LEGACY_DATABASE_FILE_NAME);
    let database = fixture.state.join(DATABASE_FILE_NAME);
    std::os::unix::fs::symlink(LEGACY_DATABASE_FILE_NAME, &database).expect("database symlink");
    assert!(!legacy.exists());

    let error = failure(fixture.usine(&["task", "get", "missing"]));

    assert!(!legacy.exists(), "legacy database was created: {error}");
    assert!(
        fs::symlink_metadata(&database)
            .expect("database symlink remains")
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn opens_a_state_directory_reached_through_a_symlink() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    let real_state = fixture.path("real-state");
    fs::create_dir_all(&real_state).expect("real state directory");
    let linked_state = fixture.path("linked-state");
    std::os::unix::fs::symlink(&real_state, &linked_state).expect("state directory symlink");
    let registration = fixture.registration("repo-main", &repository);

    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .arg("--state-dir")
        .arg(&linked_state)
        .args(["repository", "register", fixture.text(&registration)])
        .output()
        .expect("run usine");
    let registered = success(output);
    assert_eq!(registered["id"].as_str(), Some("repo-main"));
    assert!(real_state.join(DATABASE_FILE_NAME).exists());
}

#[cfg(unix)]
#[test]
fn preserves_a_repository_path_ending_in_whitespace() {
    let fixture = Fixture::new();
    let repository = fixture.repository("repo ");
    let canonical = fs::canonicalize(&repository).expect("canonical repository path");

    let registered = fixture.register("repo-trailing-space", &repository);
    assert_eq!(registered["path"].as_str(), canonical.to_str());
}

#[test]
fn admits_and_reads_an_empty_acceptance_list() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    fixture.register("repo-main", &repository);

    let admitted = fixture.admit("task-empty", "repo-main", json!([]));
    assert_eq!(admitted["acceptance"], json!([]));
    assert_eq!(admitted["baseSha"].as_str(), Some(VALID_SHA));

    let read = success(fixture.usine(&["task", "get", "task-empty"]));
    assert_eq!(read, admitted);
}

#[test]
fn admits_and_reads_more_than_one_hundred_acceptance_items() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    fixture.register("repo-main", &repository);
    let acceptance = json!(
        (0..101)
            .map(|index| format!("criterion {index}"))
            .collect::<Vec<_>>()
    );

    let admitted = fixture.admit("task-bulk", "repo-main", acceptance.clone());
    assert_eq!(admitted["acceptance"], acceptance);
    let read = success(fixture.usine(&["task", "get", "task-bulk"]));
    assert_eq!(read["acceptance"].as_array().map(Vec::len), Some(101));
    assert_eq!(read["acceptance"], acceptance);
}

#[test]
fn validates_each_acceptance_item() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    fixture.register("repo-main", &repository);

    let blank = fixture.task("task-blank", "repo-main", json!(["First", "  "]));
    let error = failure(fixture.usine(&["task", "submit", fixture.text(&blank)]));
    assert!(error.contains("acceptance[1] must not be blank"), "{error}");

    let acceptance = json!(["The CLI admits it.", "The CLI reads it back."]);
    let admitted = fixture.admit("task-valid", "repo-main", acceptance.clone());
    assert_eq!(admitted["acceptance"], acceptance);
    assert_eq!(
        success(fixture.usine(&["task", "get", "task-valid"]))["acceptance"],
        acceptance
    );
}

#[test]
fn defaults_missing_acceptance_to_an_empty_list() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    fixture.register("repo-main", &repository);
    let contract = fixture.json_file(
        "task-default.json",
        &json!({
            "id": "task-default",
            "repositoryId": "repo-main",
            "baseSha": VALID_SHA,
            "instructions": "Implement the accepted behavior.",
        }),
    );

    let admitted = success(fixture.usine(&["task", "submit", fixture.text(&contract)]));
    assert_eq!(admitted["acceptance"], json!([]));
    assert_eq!(
        success(fixture.usine(&["task", "get", "task-default"]))["acceptance"],
        json!([])
    );
}

#[test]
fn rejects_superficially_valid_looking_base_shas() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    fixture.register("repo-main", &repository);

    let invalid = [
        "A".repeat(40),
        "a".repeat(39),
        "a".repeat(41),
        format!("{}g", "a".repeat(39)),
        format!(" {} ", "a".repeat(40)),
    ];
    for (index, base_sha) in invalid.iter().enumerate() {
        let contract = fixture.json_file(
            &format!("invalid-{index}.json"),
            &json!({
                "id": "task-invalid",
                "repositoryId": "repo-main",
                "baseSha": base_sha,
                "instructions": "Implement.",
                "acceptance": [],
            }),
        );
        let error = failure(fixture.usine(&["task", "submit", fixture.text(&contract)]));
        assert!(error.contains("baseSha"), "{base_sha:?}: {error}");
        assert!(failure(fixture.usine(&["task", "get", "task-invalid"])).contains("not found"));
    }

    let admitted = fixture.admit("task-valid", "repo-main", json!([]));
    assert_eq!(admitted["baseSha"].as_str(), Some(VALID_SHA));
}

#[test]
fn linked_worktrees_share_one_writer_while_independent_repositories_admit() {
    let fixture = Fixture::new();
    let main = fixture.repository("main");
    let linked = fixture.worktree(&main, "linked");
    let other = fixture.repository("other");

    let main_registration = fixture.register("repo-main", &main);
    let linked_registration = fixture.register("repo-linked", &linked);
    assert_ne!(main_registration["path"], linked_registration["path"]);
    assert_eq!(
        main_registration["writerIdentity"],
        linked_registration["writerIdentity"]
    );

    fixture.admit("task-main", "repo-main", json!([]));
    let error = failure(fixture.usine(&[
        "task",
        "submit",
        fixture.text(&fixture.task("task-linked", "repo-linked", json!([]))),
    ]));
    assert!(
        error.contains("already has active writer task 'task-main'"),
        "{error}"
    );
    assert!(failure(fixture.usine(&["task", "get", "task-linked"])).contains("not found"));

    fixture.register("repo-other", &other);
    fixture.admit("task-other", "repo-other", json!([]));
    assert_eq!(
        success(fixture.usine(&["task", "get", "task-other"]))["repositoryId"].as_str(),
        Some("repo-other")
    );

    let still_rejected = failure(fixture.usine(&[
        "task",
        "submit",
        fixture.text(&fixture.task("task-linked-again", "repo-linked", json!([]))),
    ]));
    assert!(
        still_rejected.contains("already has active writer task 'task-main'"),
        "{still_rejected}"
    );
}

#[test]
fn reports_unknown_repository_and_task_ids() {
    let fixture = Fixture::new();
    let error = failure(fixture.usine(&["repository", "get", "missing"]));
    assert!(
        error.contains("repository 'missing' was not found"),
        "{error}"
    );

    let repository = fixture.repository("main");
    fixture.register("repo-main", &repository);
    let contract = fixture.task("task-missing-repository", "unknown", json!([]));
    let error = failure(fixture.usine(&["task", "submit", fixture.text(&contract)]));
    assert!(
        error.contains("repository 'unknown' was not found"),
        "{error}"
    );

    let error = failure(fixture.usine(&["task", "get", "missing"]));
    assert!(error.contains("task 'missing' was not found"), "{error}");
}

#[test]
fn uses_usine_state_dir_from_the_environment() {
    let fixture = Fixture::new();
    let repository = fixture.repository("main");
    let registration = fixture.registration("repo-main", &repository);

    let output = Command::new(env!("CARGO_BIN_EXE_usine"))
        .env("USINE_STATE_DIR", &fixture.state)
        .args(["repository", "register", fixture.text(&registration)])
        .output()
        .expect("run usine");
    let registered = success(output);
    assert_eq!(registered["id"].as_str(), Some("repo-main"));
    assert!(fixture.state.join(DATABASE_FILE_NAME).exists());
}
