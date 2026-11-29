//! Isolated writer worktrees, exact-SHA freezing, and disposable host checks.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::db::now_ms;
use crate::environment;
use crate::error::{Error, Result};
use crate::model::{CheckKind, CheckResult, CheckStatus, ProjectCheck, Repository, Task};

const MAX_STREAM_CHARS: usize = 16_384;
const CHECK_POLL: Duration = Duration::from_millis(25);

pub fn prepare_writer(
    repository: &Repository,
    task: &Task,
    activation: i64,
    worktree: &Path,
) -> Result<()> {
    let root = git(
        Path::new(&repository.path),
        "inspect repository root",
        &["rev-parse", "--show-toplevel"],
    )?;
    let root = fs::canonicalize(root.trim()).map_err(|source| Error::Io {
        action: "canonicalize Git root",
        path: root.trim().into(),
        source,
    })?;
    let registered = fs::canonicalize(&repository.path).map_err(|source| Error::Io {
        action: "canonicalize repository path",
        path: repository.path.clone().into(),
        source,
    })?;
    if root != registered {
        return Err(Error::NotGitRepository {
            path: repository.path.clone().into(),
            detail: format!("its Git root is {}", root.display()),
        });
    }
    git(
        &root,
        "verify base commit",
        &["cat-file", "-e", &format!("{}^{{commit}}", task.base_sha)],
    )?;

    if let Some(parent) = worktree.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            action: "create worktree directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }
    cleanup_worktree(&root, worktree)?;
    let worktree_text = worktree.to_str().ok_or_else(|| Error::Git {
        action: "prepare worktree",
        detail: "worktree path is not valid UTF-8".to_owned(),
    })?;
    git(
        &root,
        "add writer worktree",
        &["worktree", "add", "--detach", worktree_text, &task.base_sha],
    )?;
    write_brief(worktree, repository, task, activation)?;
    let status = git(
        worktree,
        "inspect writer worktree",
        &["status", "--porcelain"],
    )?;
    if !status.trim().is_empty() {
        return Err(Error::DirtyWorktree(worktree.to_path_buf()));
    }
    Ok(())
}

pub fn freeze(task_id: &str, worktree: &Path, base_sha: &str) -> Result<String> {
    let status = git(
        worktree,
        "inspect candidate worktree",
        &["status", "--porcelain"],
    )?;
    if !status.trim().is_empty() {
        return Err(Error::DirtyWorktree(worktree.to_path_buf()));
    }
    let candidate = git(worktree, "read candidate HEAD", &["rev-parse", "HEAD"])?;
    let candidate = candidate.trim().to_owned();
    if !crate::model::is_exact_sha(&candidate) {
        return Err(Error::Git {
            action: "read candidate HEAD",
            detail: format!("HEAD is not an exact SHA: {candidate}"),
        });
    }
    if candidate == base_sha {
        return Err(Error::EmptyCandidate {
            task_id: task_id.to_owned(),
            base_sha: base_sha.to_owned(),
        });
    }
    let mut ancestor = Command::new("git");
    ancestor
        .arg("-C")
        .arg(worktree)
        .args(["merge-base", "--is-ancestor", base_sha, &candidate]);
    environment::apply_credential_free(&mut ancestor);
    let status = ancestor.output().map_err(|source| Error::Io {
        action: "verify candidate ancestry",
        path: "git".into(),
        source,
    })?;
    if !status.status.success() {
        return Err(Error::CandidateNotDescendant {
            base_sha: base_sha.to_owned(),
            candidate_sha: candidate,
        });
    }
    Ok(candidate)
}

pub fn run_checks(
    repository: &Repository,
    state_root: &Path,
    task: &Task,
    activation: i64,
    candidate_sha: &str,
) -> Result<Vec<CheckResult>> {
    let Some(project_check) = repository.project_check.as_ref() else {
        return Err(Error::ChecksNotConfigured(repository.id.clone()));
    };
    let checkout = state_root.join("checkouts").join(format!(
        "{}-{activation}-{}",
        task.id,
        &candidate_sha[..12]
    ));
    if let Some(parent) = checkout.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            action: "create checkout directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }
    cleanup_worktree(Path::new(&repository.path), &checkout)?;
    let checkout_text = checkout.to_str().ok_or_else(|| Error::Git {
        action: "prepare check checkout",
        detail: "checkout path is not valid UTF-8".to_owned(),
    })?;
    git(
        Path::new(&repository.path),
        "add check checkout",
        &["worktree", "add", "--detach", checkout_text, candidate_sha],
    )?;
    let checked_head = git(&checkout, "read checkout HEAD", &["rev-parse", "HEAD"])?;
    if checked_head.trim() != candidate_sha {
        let _ = cleanup_worktree(Path::new(&repository.path), &checkout);
        return Err(Error::Git {
            action: "prepare check checkout",
            detail: format!(
                "checkout HEAD {} does not match {candidate_sha}",
                checked_head.trim()
            ),
        });
    }

    let result: Result<Vec<CheckResult>> = (|| {
        let mut results = Vec::new();
        let project = run_one(
            task,
            activation,
            candidate_sha,
            CheckKind::Project,
            "project",
            project_check,
            &checkout,
        )?;
        let project_passed = project.status == CheckStatus::Passed;
        results.push(project);
        if project_passed {
            for check in &repository.acceptance_checks {
                results.push(run_one(
                    task,
                    activation,
                    candidate_sha,
                    CheckKind::Acceptance,
                    &check.id,
                    &ProjectCheck {
                        command: check.command.clone(),
                        timeout_ms: check.timeout_ms,
                    },
                    &checkout,
                )?);
            }
        }
        Ok(results)
    })();
    let _ = cleanup_worktree(Path::new(&repository.path), &checkout);
    result
}

fn run_one(
    task: &Task,
    activation: i64,
    candidate_sha: &str,
    kind: CheckKind,
    name: &str,
    check: &ProjectCheck,
    checkout: &Path,
) -> Result<CheckResult> {
    let output = run_command(checkout, check)?;
    Ok(CheckResult {
        task_id: task.id.clone(),
        activation,
        candidate_sha: candidate_sha.to_owned(),
        kind,
        name: name.to_owned(),
        command: check.command.clone(),
        status: output.status,
        exit_code: output.exit_code,
        stdout: output.stdout,
        stderr: output.stderr,
        duration_ms: output.duration_ms,
        created_at_ms: now_ms()?,
    })
}

struct CommandOutput {
    status: CheckStatus,
    exit_code: Option<i64>,
    stdout: String,
    stderr: String,
    duration_ms: i64,
}

fn run_command(checkout: &Path, check: &ProjectCheck) -> Result<CommandOutput> {
    let temporary = tempfile::tempdir().map_err(|source| Error::Io {
        action: "create check output directory",
        path: "temporary".into(),
        source,
    })?;
    let stdout_path = temporary.path().join("stdout");
    let stderr_path = temporary.path().join("stderr");
    let stdout_file = fs::File::create(&stdout_path).map_err(|source| Error::Io {
        action: "create check stdout",
        path: stdout_path.clone(),
        source,
    })?;
    let stderr_file = fs::File::create(&stderr_path).map_err(|source| Error::Io {
        action: "create check stderr",
        path: stderr_path.clone(),
        source,
    })?;

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(&check.command)
        .current_dir(checkout)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    environment::apply_credential_free(&mut command);
    let started = Instant::now();
    let mut child = command.spawn().map_err(|source| Error::Io {
        action: "start check",
        path: "sh".into(),
        source,
    })?;

    let timeout = Duration::from_millis(check.timeout_ms);
    let (status, exit_code) = loop {
        match child.try_wait().map_err(|source| Error::Io {
            action: "observe check",
            path: "sh".into(),
            source,
        })? {
            Some(status) => {
                let code = status.code().map(i64::from);
                break (
                    if status.success() {
                        CheckStatus::Passed
                    } else {
                        CheckStatus::Failed
                    },
                    code,
                );
            }
            None if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break (CheckStatus::TimedOut, None);
            }
            None => std::thread::sleep(CHECK_POLL),
        }
    };
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let mut stdout = read_bounded(&stdout_path)?;
    let mut stderr = read_bounded(&stderr_path)?;
    if status == CheckStatus::TimedOut {
        stderr.push_str("\n[check timed out]\n");
        stderr = truncate_chars(stderr);
    }
    if status == CheckStatus::Failed && stderr.is_empty() {
        stderr = "check exited non-zero".to_owned();
    }
    stdout.shrink_to_fit();
    Ok(CommandOutput {
        status,
        exit_code,
        stdout,
        stderr,
        duration_ms,
    })
}

fn read_bounded(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|source| Error::Io {
        action: "read check output",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(truncate_chars(String::from_utf8_lossy(&bytes).into_owned()))
}

fn truncate_chars(value: String) -> String {
    if value.chars().count() <= MAX_STREAM_CHARS {
        return value;
    }
    let head: String = value.chars().take(MAX_STREAM_CHARS / 2).collect();
    let tail: String = value
        .chars()
        .skip(value.chars().count() - MAX_STREAM_CHARS / 2)
        .collect();
    format!("{head}\n[output truncated]\n{tail}")
}

pub fn cleanup_worktree(repository: &Path, worktree: &Path) -> Result<()> {
    if !worktree.exists() {
        return Ok(());
    }
    let worktree_text = worktree.to_str().ok_or_else(|| Error::Git {
        action: "remove worktree",
        detail: "worktree path is not valid UTF-8".to_owned(),
    })?;
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repository)
        .args(["worktree", "remove", "--force", worktree_text]);
    environment::apply_credential_free(&mut command);
    let removed = command.output();
    if !matches!(&removed, Ok(output) if output.status.success()) && worktree.exists() {
        fs::remove_dir_all(worktree).map_err(|source| Error::Io {
            action: "remove worktree directory",
            path: worktree.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn write_brief(
    worktree: &Path,
    repository: &Repository,
    task: &Task,
    activation: i64,
) -> Result<()> {
    let brief = worktree.join("brief.md");
    let excluded = git(
        worktree,
        "find worktree exclude file",
        &["rev-parse", "--git-path", "info/exclude"],
    )?;
    let excluded = PathBuf::from(excluded.trim());
    let excluded = if excluded.is_absolute() {
        excluded
    } else {
        worktree.join(excluded)
    };
    if let Some(parent) = excluded.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            action: "create Git exclude directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let mut exclude_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&excluded)
        .map_err(|source| Error::Io {
            action: "open Git exclude file",
            path: excluded.clone(),
            source,
        })?;
    writeln!(exclude_file, "/brief.md").map_err(|source| Error::Io {
        action: "write Git exclude file",
        path: excluded.clone(),
        source,
    })?;

    let mut body = String::new();
    body.push_str(&format!("# Usine brief for task {}\n\n", task.id));
    body.push_str(&format!(
        "Repository: {}/{} ({})\nBase SHA: {}\nActivation: {}\n\n",
        repository.owner, repository.name, repository.id, task.base_sha, activation
    ));
    body.push_str("## Instructions\n\n");
    body.push_str(task.instructions.trim());
    body.push_str("\n\n## Acceptance\n\n");
    for item in &task.acceptance {
        body.push_str(&format!("- {}\n", item.trim()));
    }
    if !task.non_goals.is_empty() {
        body.push_str("\n## Non-goals\n\n");
        for item in &task.non_goals {
            body.push_str(&format!("- {}\n", item.trim()));
        }
    }
    body.push_str(
        "\n## Working agreement\n\n\
         - Work only in this isolated worktree.\n\
         - Commit the completed change to HEAD with a clear message. The host freezes\n  \
           HEAD only when the worktree is clean and the commit descends from the base SHA.\n\
         - Do not push, open pull requests, or look for Forge credentials.\n",
    );
    fs::write(&brief, body).map_err(|source| Error::Io {
        action: "write brief.md",
        path: brief.clone(),
        source,
    })?;
    set_read_only(&brief)?;
    Ok(())
}

fn set_read_only(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(0o444);
        fs::set_permissions(path, permissions).map_err(|source| Error::Io {
            action: "make brief.md read-only",
            path: path.to_path_buf(),
            source,
        })?;
    }
    #[cfg(not(unix))]
    {
        let mut permissions = fs::metadata(path)
            .map_err(|source| Error::Io {
                action: "inspect brief.md",
                path: path.to_path_buf(),
                source,
            })?
            .permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).map_err(|source| Error::Io {
            action: "make brief.md read-only",
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn git(repository: &Path, action: &'static str, arguments: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repository).args(arguments);
    environment::apply_credential_free(&mut command);
    let output = command.output().map_err(|source| Error::Io {
        action,
        path: "git".into(),
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Git {
            action,
            detail: String::from_utf8_lossy(&output.stderr)
                .trim()
                .chars()
                .take(2000)
                .collect(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
