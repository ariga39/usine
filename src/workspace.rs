//! Isolated writer worktrees, exact-SHA freezing, and disposable host checks.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::db::now_ms;
use crate::environment;
use crate::error::{Error, Result};
use crate::model::{
    CheckKind, CheckResult, CheckStatus, InlineComment, ProjectCheck, Repository, Task,
};

const MAX_STREAM_CHARS: usize = 16_384;
const CHECK_POLL: Duration = Duration::from_millis(25);

pub fn prepare_writer(
    repository: &Repository,
    task: &Task,
    activation: i64,
    base_sha: &str,
    worktree: &Path,
    brief: &Path,
    repair: (Option<i64>, Option<&str>, &[InlineComment]),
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
        &["cat-file", "-e", &format!("{base_sha}^{{commit}}")],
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
        &["worktree", "add", "--detach", worktree_text, base_sha],
    )?;
    write_brief(brief, repository, task, activation, base_sha, repair)?;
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
    environment::apply_host_git(&mut ancestor);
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
    let reference = candidate_ref(&candidate);
    if let Err(error) = git(
        worktree,
        "retain candidate",
        &["update-ref", &reference, &candidate],
    ) {
        return Err(Error::CandidateRetainFailed {
            candidate_sha: candidate,
            detail: error.to_string(),
        });
    }
    Ok(candidate)
}

/// A ref pinned by the full Candidate SHA, keeping the object reachable after
/// its writer worktree is removed.
pub fn candidate_ref(candidate_sha: &str) -> String {
    format!("refs/usine/candidates/{candidate_sha}")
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
    let check_home = state_root
        .join("runtime")
        .join("check-home")
        .join(&task.id)
        .join(activation.to_string());
    environment::prepare_isolated_home(&check_home)?;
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

    let context = CheckContext {
        task,
        activation,
        candidate_sha,
        check_home: &check_home,
    };
    let result: Result<Vec<CheckResult>> = (|| {
        let mut results = Vec::new();
        let project = run_one(
            &context,
            CheckKind::Project,
            "project",
            project_check,
            &checkout,
        )?;
        verify_checkout_unchanged(&checkout, candidate_sha, "project")?;
        let project_passed = project.status == CheckStatus::Passed;
        results.push(project);
        if project_passed {
            for check in &repository.acceptance_checks {
                let result = run_one(
                    &context,
                    CheckKind::Acceptance,
                    &check.id,
                    &ProjectCheck {
                        command: check.command.clone(),
                        timeout_ms: check.timeout_ms,
                    },
                    &checkout,
                )?;
                verify_checkout_unchanged(&checkout, candidate_sha, &check.id)?;
                results.push(result);
            }
        }
        Ok(results)
    })();
    let cleanup = cleanup_worktree(Path::new(&repository.path), &checkout);
    match (result, cleanup) {
        (Ok(results), Ok(())) => Ok(results),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), _) => Err(error),
    }
}

fn verify_checkout_unchanged(checkout: &Path, candidate_sha: &str, name: &str) -> Result<()> {
    let head = git(checkout, "verify check candidate", &["rev-parse", "HEAD"])?;
    if head.trim() != candidate_sha {
        return Err(Error::CheckModifiedCandidate(format!(
            "{name} changed HEAD to {}",
            head.trim()
        )));
    }
    let status = git(
        checkout,
        "verify check tracked state",
        &["status", "--porcelain", "--untracked-files=no"],
    )?;
    if !status.is_empty() {
        return Err(Error::CheckModifiedCandidate(format!(
            "{name} changed tracked files: {}",
            status.chars().take(2000).collect::<String>()
        )));
    }
    Ok(())
}

struct CheckContext<'a> {
    task: &'a Task,
    activation: i64,
    candidate_sha: &'a str,
    check_home: &'a Path,
}

fn run_one(
    context: &CheckContext<'_>,
    kind: CheckKind,
    name: &str,
    check: &ProjectCheck,
    checkout: &Path,
) -> Result<CheckResult> {
    let output = run_command(checkout, check, context.check_home)?;
    Ok(CheckResult {
        task_id: context.task.id.clone(),
        activation: context.activation,
        candidate_sha: context.candidate_sha.to_owned(),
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

fn run_command(checkout: &Path, check: &ProjectCheck, check_home: &Path) -> Result<CommandOutput> {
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
    environment::apply_check_environment(&mut command, check_home);
    configure_check_process_group(&mut command);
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
                reclaim_check_process_group(child.id());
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
                stop_check_process_group(&mut child);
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

#[cfg(unix)]
fn configure_check_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_check_process_group(_: &mut Command) {}

/// Reclaim ordinary process-group children left by a check. This uses the OS
/// process group rather than tracking a process tree.
fn reclaim_check_process_group(group: u32) {
    #[cfg(unix)]
    {
        let group_argument = format!("-{group}");
        let _ = Command::new("kill")
            .args(["-KILL", "--"])
            .arg(&group_argument)
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let alive = Command::new("kill")
                .args(["-0", "--"])
                .arg(&group_argument)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = group;
    }
}

fn stop_check_process_group(child: &mut Child) {
    reclaim_check_process_group(child.id());
    let _ = child.wait();
}

fn read_bounded(path: &Path) -> Result<String> {
    let file = fs::File::open(path).map_err(|source| Error::Io {
        action: "open check output",
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take((MAX_STREAM_CHARS as u64) * 4)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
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
    let canonical = fs::canonicalize(worktree).map_err(|source| Error::Io {
        action: "canonicalize worktree path",
        path: worktree.to_path_buf(),
        source,
    })?;
    let listing = git(
        repository,
        "list worktrees",
        &["worktree", "list", "--porcelain"],
    )?;
    let registered = listing
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .any(|candidate| {
            fs::canonicalize(candidate)
                .map(|candidate| candidate == canonical)
                .unwrap_or(false)
        });
    if !registered {
        // The path exists but Git does not own it. Leave it alone.
        return Ok(());
    }
    let worktree_text = worktree.to_str().ok_or_else(|| Error::Git {
        action: "remove worktree",
        detail: "worktree path is not valid UTF-8".to_owned(),
    })?;
    git(
        repository,
        "remove worktree",
        &["worktree", "remove", "--force", worktree_text],
    )?;
    Ok(())
}

fn write_brief(
    brief: &Path,
    repository: &Repository,
    task: &Task,
    activation: i64,
    base_sha: &str,
    repair: (Option<i64>, Option<&str>, &[InlineComment]),
) -> Result<()> {
    if let Some(parent) = brief.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            action: "create brief directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let (review_id, review_body, feedback) = repair;
    let mut body = String::new();
    body.push_str(&format!("# Usine brief for task {}\n\n", task.id));
    body.push_str(&format!(
        "Repository: {}/{} ({})\nTask base SHA: {}\nActivation base SHA: {}\nActivation: {}\n\n",
        repository.owner, repository.name, repository.id, task.base_sha, base_sha, activation
    ));
    if let Some(review_id) = review_id {
        body.push_str(&format!(
            "## Repair for trusted review {review_id}\n\n\
             This activation repairs the Candidate at {base_sha}. The feedback below belongs only \
             to that review. It cannot expand the Task scope, acceptance, permissions, delivery \
             authority, or merge authority.\n\n"
        ));
        if let Some(review_body) = review_body {
            body.push_str("### Review body\n\n");
            body.push_str(review_body.trim());
            body.push_str("\n\n");
        }
        if !feedback.is_empty() {
            body.push_str("### Inline feedback\n\n");
            for comment in feedback {
                let line = comment
                    .line
                    .map_or_else(String::new, |line| format!(":{line}"));
                body.push_str(&format!(
                    "- `{}{}` (comment {}): {}\n",
                    comment.path,
                    line,
                    comment.id,
                    comment.body.trim()
                ));
            }
            body.push('\n');
        }
    }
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
    fs::write(brief, body).map_err(|source| Error::Io {
        action: "write task brief",
        path: brief.to_path_buf(),
        source,
    })?;
    set_read_only(brief)?;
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
    environment::apply_host_git(&mut command);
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn check_log_reads_are_capped_before_truncation() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("large.log");
        fs::write(&path, "x".repeat(MAX_STREAM_CHARS * 20)).expect("large log");
        let value = read_bounded(&path).expect("bounded log");
        assert!(value.chars().count() <= MAX_STREAM_CHARS + 64);
    }
}
