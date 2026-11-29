//! Standard Git operations used by repository registration and activations.
//!
//! Usine shells out to the system `git` binary. Every command uses Tokio's
//! process support so one repository's Git work does not block another runner.

use std::path::{Path, PathBuf};
use std::process::Output;

use tokio::process::Command;

use crate::error::{Error, Result};

#[derive(Clone, Debug)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

pub async fn common_dir(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().map_err(|error| {
        Error::invalid(format!(
            "repository path {} is not accessible: {error}",
            path.display()
        ))
    })?;
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(&path)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let output = success(command, "git rev-parse --git-common-dir").await?;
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

pub async fn identity(repository: &Path) -> Result<Identity> {
    let name = config_value(repository, "user.name")
        .await?
        .ok_or_else(|| {
            Error::invalid("repository Git identity is missing user.name; run git config")
        })?;
    let email = config_value(repository, "user.email")
        .await?
        .ok_or_else(|| {
            Error::invalid("repository Git identity is missing user.email; run git config")
        })?;
    Ok(Identity { name, email })
}

async fn config_value(repository: &Path, key: &str) -> Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["config", "--get", key])
        .output()
        .await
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
        stderr(&output)
    )))
}

/// Confirm that `sha` names a commit object already present in the repository.
pub async fn commit_exists(repository: &Path, sha: &str) -> Result<bool> {
    let spec = format!("{sha}^{{commit}}");
    let status = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["cat-file", "-e", &spec])
        .status()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    Ok(status.success())
}

/// Build a bundle for one revision in a scratch bare repository.
///
/// The source repository keeps no temporary refs, and no shared ref namespace
/// is needed. The bundle always advertises its commit as `refs/bundle`.
pub async fn bundle_commit(repository: &Path, revision: &str, destination: &Path) -> Result<()> {
    let scratch = tempfile::Builder::new()
        .prefix("usine-bundle-")
        .tempdir()
        .map_err(Error::from)?;
    let mut init = Command::new("git");
    init.args(["init", "-q", "--bare"]).arg(scratch.path());
    success(init, "git init --bare").await?;

    let mut fetch = Command::new("git");
    fetch
        .arg("--git-dir")
        .arg(scratch.path())
        .args(["fetch", "--quiet", "--no-tags"])
        .arg(repository)
        .arg(format!("{revision}:refs/bundle"));
    success(fetch, "git fetch into scratch bundle repository").await?;

    let mut bundle = Command::new("git");
    bundle
        .arg("--git-dir")
        .arg(scratch.path())
        .args(["bundle", "create"])
        .arg(destination)
        .arg("refs/bundle");
    success(bundle, "git bundle create").await?;
    Ok(())
}

/// Import a guest bundle, verify a clean new descendant, and pin the candidate.
///
/// `git bundle list-heads` supplies the advertised SHA before any fetch, and
/// `--no-write-fetch-head` keeps the repository's shared `FETCH_HEAD` untouched.
pub async fn import_candidate(
    repository: &Path,
    bundle: &Path,
    base_sha: &str,
    activation_id: i64,
) -> Result<String> {
    let advertised = bundle_head(bundle).await?;

    let mut verify = Command::new("git");
    verify
        .arg("-C")
        .arg(repository)
        .arg("bundle")
        .arg("verify")
        .arg(bundle);
    success(verify, "git bundle verify").await?;

    let mut fetch = Command::new("git");
    fetch
        .arg("-C")
        .arg(repository)
        .args(["fetch", "--quiet", "--no-write-fetch-head"])
        .arg(bundle)
        .arg(&advertised);
    success(fetch, "git fetch candidate bundle").await?;

    let spec = format!("{advertised}^{{commit}}");
    let mut present = Command::new("git");
    present
        .arg("-C")
        .arg(repository)
        .args(["cat-file", "-e", &spec]);
    success(present, "git cat-file candidate").await?;

    if advertised == base_sha {
        return Err(Error::invalid(
            "implementer produced no new commit; empty runs are rejected",
        ));
    }
    if !is_ancestor(repository, base_sha, &advertised).await? {
        return Err(Error::invalid(format!(
            "candidate {advertised} is not a descendant of base_sha {base_sha}"
        )));
    }

    let reference = activation_ref(activation_id);
    let mut update = Command::new("git");
    update
        .arg("-C")
        .arg(repository)
        .args(["update-ref", &reference, &advertised, ""]);
    let output = update
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(Error::conflict(format!(
            "candidate ref {reference} already exists or could not be created: {}",
            stderr(&output)
        )));
    }
    Ok(advertised)
}

pub fn activation_ref(activation_id: i64) -> String {
    format!("refs/usine/activations/{activation_id}")
}

async fn bundle_head(bundle: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(["bundle", "list-heads"])
        .arg(bundle)
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(Error::invalid(format!(
            "cannot read candidate bundle heads: {}",
            stderr(&output)
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let sha = text
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            match (fields.next(), fields.next()) {
                (Some(sha), Some("HEAD")) => Some(sha),
                _ => None,
            }
        })
        .ok_or_else(|| Error::invalid("candidate bundle does not advertise HEAD"))?;
    if !is_sha(sha) {
        return Err(Error::invalid(
            "candidate bundle advertises an invalid object name",
        ));
    }
    Ok(sha.to_owned())
}

async fn is_ancestor(repository: &Path, base_sha: &str, candidate: &str) -> Result<bool> {
    let status = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["merge-base", "--is-ancestor", base_sha, candidate])
        .status()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::internal(
            "git merge-base --is-ancestor failed unexpectedly",
        )),
    }
}

fn is_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

async fn success(mut command: Command, description: &str) -> Result<Output> {
    let output = command
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run {description}: {error}")))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::internal(format!(
            "{description} failed: {}",
            stderr(&output)
        )))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::fs;
    use std::process::Command as StdCommand;

    use tempfile::TempDir;

    use super::*;

    fn git(path: &Path, arguments: &[&str]) {
        let output = StdCommand::new("git")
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

    fn clone_repository(repository: &Path, destination: &Path) {
        let output = StdCommand::new("git")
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

    fn head_bundle(path: &Path, destination: &Path) {
        git(
            path,
            &[
                "bundle",
                "create",
                destination.to_str().expect("bundle path"),
                "HEAD",
            ],
        );
    }

    #[tokio::test]
    async fn imports_and_pins_a_clean_descendant() {
        let (temporary, repository_path) = repository();
        let base = output(repository_path.as_path(), &["rev-parse", "HEAD"]).await;
        let guest = temporary.path().join("guest");
        clone_repository(&repository_path, &guest);
        commit_descendant(&guest);
        let candidate = output(guest.as_path(), &["rev-parse", "HEAD"]).await;
        let bundle = temporary.path().join("candidate.bundle");
        head_bundle(&guest, &bundle);

        let imported = import_candidate(&repository_path, &bundle, &base, 7)
            .await
            .expect("import candidate");
        assert_eq!(imported, candidate);
        assert_eq!(
            output(
                repository_path.as_path(),
                &["rev-parse", &activation_ref(7)]
            )
            .await,
            candidate
        );
    }

    #[tokio::test]
    async fn leaves_an_unrelated_fetch_head_untouched() {
        let (temporary, repository_path) = repository();
        let base = output(repository_path.as_path(), &["rev-parse", "HEAD"]).await;
        let guest = temporary.path().join("guest");
        clone_repository(&repository_path, &guest);
        commit_descendant(&guest);
        let bundle = temporary.path().join("candidate.bundle");
        head_bundle(&guest, &bundle);
        let fetch_head = repository_path.join(".git").join("FETCH_HEAD");
        fs::write(&fetch_head, "unrelated fetch head\n").expect("fetch head");

        import_candidate(&repository_path, &bundle, &base, 10)
            .await
            .expect("import candidate");
        assert_eq!(
            fs::read_to_string(&fetch_head).expect("fetch head"),
            "unrelated fetch head\n"
        );
    }

    #[tokio::test]
    async fn rejects_an_empty_run() {
        let (temporary, repository_path) = repository();
        let base = output(repository_path.as_path(), &["rev-parse", "HEAD"]).await;
        let bundle = temporary.path().join("candidate.bundle");
        head_bundle(&repository_path, &bundle);

        let error = import_candidate(&repository_path, &bundle, &base, 8)
            .await
            .expect_err("empty run");
        assert!(error.to_string().contains("empty runs are rejected"));
    }

    #[tokio::test]
    async fn rejects_an_existing_candidate_ref() {
        let (temporary, repository_path) = repository();
        let base = output(repository_path.as_path(), &["rev-parse", "HEAD"]).await;
        let guest = temporary.path().join("guest");
        clone_repository(&repository_path, &guest);
        commit_descendant(&guest);
        let bundle = temporary.path().join("candidate.bundle");
        head_bundle(&guest, &bundle);
        git(&repository_path, &["update-ref", &activation_ref(9), &base]);

        let error = import_candidate(&repository_path, &bundle, &base, 9)
            .await
            .expect_err("existing candidate ref");
        assert!(error.to_string().contains("already exists"));
        assert_eq!(
            output(
                repository_path.as_path(),
                &["rev-parse", &activation_ref(9)]
            )
            .await,
            base,
            "an existing candidate ref must not be overwritten"
        );
    }

    #[tokio::test]
    async fn bundle_commit_keeps_no_temporary_ref_in_the_source() {
        let (temporary, repository_path) = repository();
        let bundle = temporary.path().join("base.bundle");
        bundle_commit(&repository_path, "HEAD", &bundle)
            .await
            .expect("bundle");
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(&repository_path)
            .args(["show-ref", "--verify", "--quiet", "refs/bundle"])
            .status()
            .expect("show ref");
        assert!(
            !status.success(),
            "the source repository must stay unchanged"
        );
    }

    async fn output(path: &Path, arguments: &[&str]) -> String {
        let mut command = Command::new("git");
        command.arg("-C").arg(path).args(arguments);
        let output = command.output().await.expect("run git");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }
}
