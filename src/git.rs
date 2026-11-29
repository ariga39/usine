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

/// Derive a Git-safe branch component from an admitted task id.
/// Simple ids are unchanged; ids that Git rejects as a component gain a
/// deterministic marker and hash that admitted ids cannot contain.
pub fn safe_component(value: &str) -> String {
    if !value.contains("..") && !value.ends_with('.') && !value.ends_with(".lock") {
        return value.to_owned();
    }
    let sanitized = value
        .chars()
        .map(|character| if character == '.' { '-' } else { character })
        .collect::<String>();
    let sanitized = sanitized.trim_end_matches('-');
    format!("+{:016x}-{sanitized}", stable_hash(value))
}

fn stable_hash(value: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Pin a candidate by its immutable SHA so its commit survives worktree cleanup.
pub fn pin_candidate(repository: &Path, sha: &str) -> Result<()> {
    let reference = format!("refs/usine/candidates/{sha}");
    run_git(repository, &["update-ref", &reference, sha])?;
    Ok(())
}

/// Confirm the exact candidate SHA is pinned under its immutable ref.
pub fn pinned_candidate(repository: &Path, sha: &str) -> Result<bool> {
    let reference = format!("refs/usine/candidates/{sha}");
    let output = git_output(
        repository,
        &["rev-parse", "--verify", "--quiet", &reference],
    )?;
    if !output.status.success() {
        return Ok(false);
    }
    let resolved = String::from_utf8(output.stdout)
        .map_err(|_| Error::Git("git returned non-UTF-8 output".to_owned()))?;
    Ok(resolved.trim() == sha)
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
                return Err(Error::Validation(format!(
                    "repository '{}' carries repository-level Forge authentication configuration; refusing to expose it to an isolated activation",
                    directory.display()
                )));
            }
        }
    }
    Ok(())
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
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let scheme = scheme.rsplit('.').next().unwrap_or(scheme);
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or(rest);
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return false;
    };
    !userinfo.is_empty()
}

const DELIVERY_HOST: &str = "github.com";

struct Destination {
    host: String,
    owner: String,
    name: String,
}

/// Confirm every configured and effective push destination names the
/// registered GitHub repository. All `pushurl` entries are checked.
pub fn ensure_remote_identity(
    repository: &Path,
    remote: &str,
    owner: &str,
    name: &str,
) -> Result<()> {
    let push_urls = git_config_all(repository, &format!("remote.{remote}.pushurl"))?;
    let configured = if push_urls.is_empty() {
        git_config_all(repository, &format!("remote.{remote}.url"))?
    } else {
        push_urls
    };
    if configured.is_empty() {
        return Err(Error::Validation(format!(
            "remote '{remote}' has no push destination; refusing to deliver"
        )));
    }
    for url in &configured {
        let destination = parse_destination(url).ok_or_else(|| {
            Error::Validation(format!(
                "remote '{remote}' has a push destination that is not a GitHub repository URL; refusing to push delivery elsewhere"
            ))
        })?;
        validate_destination(remote, &destination, owner, name)?;
    }
    // A rewrite must not resolve to a different network repository. Local
    // transport rewrites are already covered by the configured destinations.
    let output = git_output(
        repository,
        &["remote", "get-url", "--push", "--all", remote],
    )?;
    if output.status.success() {
        let resolved = String::from_utf8(output.stdout)
            .map_err(|_| Error::Git("git returned non-UTF-8 output".to_owned()))?;
        for url in resolved.lines().filter(|line| !line.trim().is_empty()) {
            if let Some(destination) = parse_destination(url) {
                validate_destination(remote, &destination, owner, name)?;
            }
        }
    }
    Ok(())
}

fn validate_destination(
    remote: &str,
    destination: &Destination,
    owner: &str,
    name: &str,
) -> Result<()> {
    if !destination.host.eq_ignore_ascii_case(DELIVERY_HOST)
        || !destination.owner.eq_ignore_ascii_case(owner)
        || !destination.name.eq_ignore_ascii_case(name)
    {
        return Err(Error::Validation(format!(
            "remote '{remote}' pushes to '{}/{}' on '{}', not the registered repository '{owner}/{name}' on '{DELIVERY_HOST}'; refusing to push delivery elsewhere",
            destination.owner, destination.name, destination.host
        )));
    }
    Ok(())
}

fn git_config_all(repository: &Path, key: &str) -> Result<Vec<String>> {
    let output = git_output(repository, &["config", "--get-all", key])?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::Git("git returned non-UTF-8 output".to_owned()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn parse_destination(url: &str) -> Option<Destination> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let (host, path) = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        (host, path)
    } else {
        let (authority, path) = trimmed.rsplit_once(':')?;
        if path.starts_with("//") {
            return None;
        }
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        (host, path)
    };
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split_once(']')?.0
    } else {
        host.split(':').next().unwrap_or(host)
    };
    let mut segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let name = segments.pop()?.trim_end_matches(".git");
    let owner = segments.pop()?;
    if host.is_empty() || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(Destination {
        host: host.to_owned(),
        owner: owner.to_owned(),
        name: name.to_owned(),
    })
}

/// Push an exact commit to a branch without force. The remote decides whether the
/// update is a fast-forward; rejection is reported instead of rewritten.
pub fn push_candidate(repository: &Path, remote: &str, branch: &str, sha: &str) -> Result<String> {
    let refspec = format!("{sha}:refs/heads/{branch}");
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["push", "--porcelain", remote, &refspec])
        .env_remove("USINE_GITHUB_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .output()
        .map_err(|error| Error::Git(format!("could not run git push: {error}")))?;
    if !output.status.success() {
        let message = redact_credentials(&String::from_utf8_lossy(&output.stderr));
        return Err(Error::Git(format!(
            "git push of {sha} to {branch} was rejected: {}",
            message.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Remove URL userinfo from text that may appear in Git diagnostics.
pub fn redact_credentials(value: &str) -> String {
    let mut redacted = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find("://") {
        let (prefix, tail) = rest.split_at(index);
        redacted.push_str(prefix);
        redacted.push_str("://");
        let authority_end = tail[3..]
            .find(|character: char| character == '/' || character.is_whitespace())
            .map_or(tail.len(), |offset| offset + 3);
        let authority = &tail[3..authority_end];
        if let Some((_, host)) = authority.rsplit_once('@') {
            redacted.push_str("[redacted]@");
            redacted.push_str(host);
        } else {
            redacted.push_str(authority);
        }
        rest = &tail[authority_end..];
    }
    redacted.push_str(rest);
    redacted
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
