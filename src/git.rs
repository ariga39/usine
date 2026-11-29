use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

/// Confirm that a full SHA names a commit in this repository.
pub fn ensure_commit(directory: &Path, sha: &str) -> Result<()> {
    let resolved = git_text(
        directory,
        &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
    )?;
    if resolved.trim() != sha {
        return Err(Error::Git(format!(
            "'{sha}' does not resolve to the exact commit in '{}'",
            directory.display()
        )));
    }
    Ok(())
}

pub fn head(directory: &Path) -> Result<String> {
    Ok(git_text(directory, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned())
}

/// Report working-tree changes. Ignored files never appear.
pub fn changes(directory: &Path, include_untracked: bool) -> Result<String> {
    let untracked = if include_untracked {
        "--untracked-files=all"
    } else {
        "--untracked-files=no"
    };
    git_text(directory, &["status", "--porcelain", untracked])
}

pub fn add_worktree(repository: &Path, worktree: &Path, sha: &str) -> Result<()> {
    let worktree = path_str(worktree)?;
    run_git(repository, &["worktree", "add", "--detach", worktree, sha])?;
    Ok(())
}

pub fn remove_worktree(repository: &Path, worktree: &Path) -> Result<()> {
    let worktree = path_str(worktree)?;
    run_git(repository, &["worktree", "remove", "--force", worktree])?;
    Ok(())
}

/// Pin a candidate under a task-specific ref so its commit survives worktree cleanup.
pub fn pin_candidate(repository: &Path, task_id: &str, sha: &str) -> Result<()> {
    let reference = format!("refs/usine/candidates/{task_id}");
    run_git(repository, &["update-ref", &reference, sha])?;
    Ok(())
}

pub fn is_ancestor(repository: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = git_output(
        repository,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Git(format!(
            "could not compare '{ancestor}' with '{descendant}': {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// Reject repository-level Git configuration that could expose Forge credentials
/// to a linked worktree. Such worktrees share this configuration.
pub fn ensure_no_forge_credentials(directory: &Path) -> Result<()> {
    let mut findings = Vec::new();
    for scope in ["--local", "--worktree"] {
        let output = git_output(directory, &["config", scope, "--null", "--list"])?;
        if !output.status.success() {
            continue;
        }
        for entry in output.stdout.split(|byte| *byte == 0) {
            if entry.is_empty() {
                continue;
            }
            let text = std::str::from_utf8(entry)
                .map_err(|_| Error::Git("Git configuration is not valid UTF-8".to_owned()))?;
            let (key, value) = text.split_once('\n').unwrap_or((text, ""));
            if forge_config_entry(key, value) {
                findings.push(key.to_owned());
            }
        }
    }
    if findings.is_empty() {
        Ok(())
    } else {
        findings.sort();
        findings.dedup();
        Err(Error::Validation(format!(
            "repository '{}' carries repository-level Forge authentication configuration ({}); refusing to expose it to an isolated activation",
            directory.display(),
            findings.join(", ")
        )))
    }
}

fn forge_config_entry(key: &str, value: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("credential.")
        || (key.starts_with("http.") && key.ends_with(".extraheader"))
        || key == "core.sshcommand"
        || key.starts_with("include.")
        || key.starts_with("includeif.")
        || (key.starts_with("url.") && (url_has_credentials(&key) || url_has_credentials(value)))
        || ((key.starts_with("remote.") || key.starts_with("http.")) && url_has_credentials(value))
}

fn url_has_credentials(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return false;
    };
    userinfo.contains(':')
}

fn git_text(directory: &Path, arguments: &[&str]) -> Result<String> {
    let output = git_output(directory, arguments)?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Git(format!(
            "git {} failed in '{}': {}",
            arguments.join(" "),
            directory.display(),
            message.trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| Error::Git("git returned non-UTF-8 output".to_owned()))
}

fn run_git(directory: &Path, arguments: &[&str]) -> Result<Output> {
    let output = git_output(directory, arguments)?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Git(format!(
            "git {} failed in '{}': {}",
            arguments.join(" "),
            directory.display(),
            message.trim()
        )));
    }
    Ok(output)
}

fn git_output(directory: &Path, arguments: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .map_err(|error| Error::Git(format!("could not run git: {error}")))
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::Validation(format!("path '{}' is not UTF-8", path.display())))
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
