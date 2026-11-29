//! Standard Git operations used by repository registration and activation.
//!
//! Usine intentionally shells out to the system `git` binary instead of
//! linking a Git implementation. All command construction lives here.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::error::{Error, Result};

#[derive(Clone, Debug)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

pub fn common_dir(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().map_err(|error| {
        Error::invalid(format!(
            "repository path {} is not accessible: {error}",
            path.display()
        ))
    })?;
    let output = run(
        &path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let reported = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let reported = if reported.is_absolute() {
        reported
    } else {
        path.join(reported)
    };
    reported.canonicalize().map_err(|error| {
        Error::invalid(format!(
            "repository common directory {} is not accessible: {error}",
            reported.display()
        ))
    })
}

pub fn identity(repository: &Path) -> Result<Identity> {
    let name = config_value(repository, "user.name")?.ok_or_else(|| {
        Error::invalid("repository Git identity is missing user.name; run git config")
    })?;
    let email = config_value(repository, "user.email")?.ok_or_else(|| {
        Error::invalid("repository Git identity is missing user.email; run git config")
    })?;
    Ok(Identity { name, email })
}

fn config_value(repository: &Path, key: &str) -> Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["config", "--get", key])
        .output()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ));
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    Err(Error::internal(format!(
        "git config {key} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Confirm that `sha` names a commit object already present in the repository.
pub fn ensure_commit(repository: &Path, sha: &str) -> Result<()> {
    let spec = format!("{sha}^{{commit}}");
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["cat-file", "-e", &spec])
        .output()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "base_sha {sha} does not exist in {}",
            repository.display()
        )))
    }
}

/// Create a self-contained bundle for one commit so a fresh guest can fetch it.
/// The bundle carries the caller's unique exchange directory name as an
/// isolated temporary ref, never a reusable fixed ref.
pub fn seed_bundle(repository: &Path, sha: &str, destination: &Path) -> Result<String> {
    let exchange = destination
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Error::internal("seed bundle must live in a named exchange directory"))?;
    let reference = format!("refs/usine/seeds/{exchange}");
    run(repository, &["update-ref", &reference, sha, ""])?;
    let destination = path_arg(destination)?;
    let result = run(
        repository,
        &["bundle", "create", destination.as_str(), &reference],
    );
    let _ = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["update-ref", "-d", &reference])
        .output();
    result?;
    Ok(reference)
}

pub fn ref_bundle(repository: &Path, reference: &str, destination: &Path) -> Result<()> {
    let destination = path_arg(destination)?;
    run(
        repository,
        &["bundle", "create", destination.as_str(), reference],
    )
    .map(|_| ())
}

/// Import a guest bundle, verify a new descendant commit, and pin the candidate.
pub fn import_candidate(
    repository: &Path,
    bundle: &Path,
    base_sha: &str,
    activation_id: i64,
) -> Result<String> {
    let bundle = path_arg(bundle)?;
    run(repository, &["bundle", "verify", bundle.as_str()])?;
    run(repository, &["fetch", "--quiet", bundle.as_str(), "HEAD"])?;
    let sha = rev_parse(repository, "FETCH_HEAD")?;
    if sha == base_sha {
        return Err(Error::invalid(
            "implementer produced no new commit; empty runs are rejected",
        ));
    }
    let ancestor = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["merge-base", "--is-ancestor", base_sha, &sha])
        .status()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if !ancestor.success() {
        return Err(Error::invalid(format!(
            "candidate {sha} is not a descendant of base_sha {base_sha}"
        )));
    }
    let reference = activation_ref(activation_id);
    if ref_exists(repository, &reference)? {
        return Err(Error::conflict(format!(
            "candidate ref {reference} already exists; refusing to overwrite it"
        )));
    }
    run(
        repository,
        &["update-ref", reference.as_str(), sha.as_str(), ""],
    )?;
    Ok(sha)
}

pub fn rev_parse(repository: &Path, spec: &str) -> Result<String> {
    let output = run(repository, &["rev-parse", spec])?;
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sha.len() == 40
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(sha)
    } else {
        Err(Error::internal(format!(
            "git rev-parse {spec} returned an invalid object name"
        )))
    }
}

pub fn activation_ref(activation_id: i64) -> String {
    format!("refs/usine/activations/{activation_id}")
}

fn ref_exists(repository: &Path, reference: &str) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["show-ref", "--verify", "--quiet", reference])
        .output()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::internal(format!(
            "cannot inspect ref {reference}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

fn path_arg(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::internal("Git path is not UTF-8"))
}

fn run(repository: &Path, arguments: &[&str]) -> Result<Output> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .output()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::internal(format!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn git(path: &Path, arguments: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(arguments)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn configure_identity(path: &Path) {
        git(path, &["config", "user.name", "Usine Test"]);
        git(path, &["config", "user.email", "usine@example.invalid"]);
    }

    fn repository() -> (TempDir, PathBuf) {
        let temporary = TempDir::new().expect("temporary directory");
        let path = temporary.path().join("repository");
        fs::create_dir_all(&path).expect("repository directory");
        git(&path, &["init", "-q"]);
        configure_identity(&path);
        fs::write(path.join("README.md"), "base\n").expect("write file");
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", "base"]);
        (temporary, path)
    }

    fn clone(repository: &Path, destination: &Path) {
        let output = Command::new("git")
            .args(["clone", "-q"])
            .arg(repository)
            .arg(destination)
            .output()
            .expect("clone");
        assert!(
            output.status.success(),
            "clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        configure_identity(destination);
    }

    fn commit_descendant(path: &Path) {
        fs::write(path.join("candidate.txt"), "candidate\n").expect("write candidate");
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "candidate"]);
    }

    #[test]
    fn imports_and_pins_a_clean_descendant() {
        let (temporary, repository_path) = repository();
        let base = rev_parse(&repository_path, "HEAD").expect("base");
        let guest = temporary.path().join("guest");
        clone(&repository_path, &guest);
        commit_descendant(&guest);
        let candidate = rev_parse(&guest, "HEAD").expect("candidate");
        let bundle = temporary.path().join("candidate.bundle");
        ref_bundle(&guest, "HEAD", &bundle).expect("bundle");

        let imported =
            import_candidate(&repository_path, &bundle, &base, 7).expect("import candidate");
        assert_eq!(imported, candidate);
        assert_eq!(
            rev_parse(&repository_path, &activation_ref(7)).expect("pinned"),
            candidate
        );
    }

    #[test]
    fn rejects_an_empty_run() {
        let (temporary, repository_path) = repository();
        let base = rev_parse(&repository_path, "HEAD").expect("base");
        let bundle = temporary.path().join("candidate.bundle");
        ref_bundle(&repository_path, "HEAD", &bundle).expect("bundle");

        let error = import_candidate(&repository_path, &bundle, &base, 8).expect_err("empty run");
        assert!(error.to_string().contains("empty runs are rejected"));
    }

    #[test]
    fn rejects_an_existing_candidate_ref() {
        let (temporary, repository_path) = repository();
        let base = rev_parse(&repository_path, "HEAD").expect("base");
        let guest = temporary.path().join("guest");
        clone(&repository_path, &guest);
        commit_descendant(&guest);
        let bundle = temporary.path().join("candidate.bundle");
        ref_bundle(&guest, "HEAD", &bundle).expect("bundle");
        git(&repository_path, &["update-ref", &activation_ref(9), &base]);

        let error = import_candidate(&repository_path, &bundle, &base, 9)
            .expect_err("existing candidate ref");
        assert!(error.to_string().contains("already exists"));
        assert_eq!(
            rev_parse(&repository_path, &activation_ref(9)).expect("existing ref"),
            base,
            "an existing candidate ref must not be overwritten"
        );
    }

    #[test]
    fn seed_bundle_carries_the_exact_base_without_keeping_a_ref() {
        let (_temporary, repository_path) = repository();
        let base = rev_parse(&repository_path, "HEAD").expect("base");
        git(&repository_path, &["update-ref", "refs/usine/seed", &base]);
        let exchange = tempfile::Builder::new()
            .prefix("exchange-")
            .tempdir()
            .expect("exchange directory");
        let bundle = exchange.path().join("seed.bundle");
        let reference = seed_bundle(&repository_path, &base, &bundle).expect("seed bundle");
        assert_ne!(reference, "refs/usine/seed");
        assert_eq!(
            rev_parse(&repository_path, "refs/usine/seed").expect("existing ref"),
            base,
            "seed_bundle must not clobber an existing ref"
        );
        let list = Command::new("git")
            .args(["bundle", "list-heads"])
            .arg(&bundle)
            .output()
            .expect("list bundle heads");
        assert!(
            String::from_utf8_lossy(&list.stdout)
                .lines()
                .any(|line| line.ends_with(&format!(" {reference}")))
        );
        let stored = Command::new("git")
            .arg("-C")
            .arg(&repository_path)
            .args(["show-ref", "--verify", "--quiet", &reference])
            .status()
            .expect("show ref");
        assert!(!stored.success(), "the temporary seed ref must be removed");
    }
}
