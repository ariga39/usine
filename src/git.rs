use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, Result};

pub struct InspectedRepository {
    pub path: String,
    pub writer_identity: String,
}

/// Resolve a working tree and the Git directory shared by its linked worktrees.
pub fn inspect(path: &str) -> Result<InspectedRepository> {
    let requested = Path::new(path);
    let canonical_path = fs::canonicalize(requested).map_err(|error| {
        Error::Validation(format!(
            "repository path '{path}' is not accessible: {error}"
        ))
    })?;
    if !canonical_path.is_dir() {
        return Err(Error::Validation(format!(
            "repository path '{path}' is not a directory"
        )));
    }
    let working_tree = git_path(
        &canonical_path,
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
    )?;
    let common_directory = git_path(
        &canonical_path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(InspectedRepository {
        path: path_string(&working_tree)?,
        writer_identity: path_string(&common_directory)?,
    })
}

fn git_path(directory: &Path, arguments: &[&str]) -> Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .map_err(|error| Error::Git(format!("could not run git: {error}")))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim();
        let detail = if message.is_empty() {
            "the path is not a local Git worktree"
        } else {
            message
        };
        return Err(Error::Git(format!(
            "'{}' is not a local Git worktree: {detail}",
            directory.display()
        )));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| Error::Git("git returned a non-UTF-8 path".to_owned()))?;
    let reported = stdout
        .strip_suffix("\r\n")
        .or_else(|| stdout.strip_suffix('\n'))
        .unwrap_or(stdout);
    if reported.is_empty() {
        return Err(Error::Git(
            "git returned an empty repository path".to_owned(),
        ));
    }
    let reported = Path::new(reported);
    let absolute = if reported.is_absolute() {
        reported.to_path_buf()
    } else {
        directory.join(reported)
    };
    fs::canonicalize(&absolute).map_err(|error| {
        Error::Git(format!(
            "could not resolve git path '{}': {error}",
            absolute.display()
        ))
    })
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        Error::Validation(format!(
            "repository path '{}' is not valid UTF-8",
            path.display()
        ))
    })
}
