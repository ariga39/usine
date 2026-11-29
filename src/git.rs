use std::path::Path;

use tokio::process::Command;

use crate::error::{Error, Result};

/// Resolve the canonical common Git directory for a path inside a worktree.
///
/// Linked worktrees report the same common directory, so they share one
/// repository identity. Git is executed asynchronously and never alongside a
/// blocking database critical section.
pub async fn common_dir(path: &Path) -> Result<String> {
    let path = tokio::fs::canonicalize(path).await.map_err(|error| {
        Error::invalid(format!(
            "repository path {} is not accessible: {error}",
            path.display()
        ))
    })?;

    let output = Command::new("git")
        .arg("-C")
        .arg(&path)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;

    if !output.status.success() {
        return Err(Error::invalid(format!(
            "{} is not a Git repository: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let reported = String::from_utf8(output.stdout)
        .map_err(|_| Error::invalid("git returned a common directory that is not UTF-8"))?;
    let reported = reported.strip_suffix('\n').unwrap_or(&reported);
    if reported.is_empty() {
        return Err(Error::invalid("git returned an empty common directory"));
    }

    let reported = Path::new(reported);
    let common = if reported.is_absolute() {
        reported.to_path_buf()
    } else {
        path.join(reported)
    };
    let common = tokio::fs::canonicalize(&common).await.map_err(|error| {
        Error::invalid(format!(
            "repository common directory {} is not accessible: {error}",
            common.display()
        ))
    })?;

    common
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid("repository common directory is not UTF-8"))
}
