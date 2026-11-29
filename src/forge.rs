//! Forge delivery boundary: ordinary branch push, one reusable PR, selected CI
//! checks, trusted native reviews, approval evidence, and expected-head merge.
//!
//! GitHub API calls use the host `gh` CLI and its existing credential store.
//! Forge credentials are never copied into an Implementer or host check.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::error::{Error, Result};
use crate::model::{
    DeliveryCheck, InlineComment, MAX_FEEDBACK_BODY_CHARS, MAX_FEEDBACK_COMMENTS,
    MAX_REVIEW_BODY_CHARS, ReviewVerdict, TrustedReviewer, TrustedReviewerKind,
};

const MAX_API_DETAIL: usize = 2_000;
const MAX_CHECK_PAGE: usize = 100;
const MAX_REVIEW_PAGE: usize = 100;

#[derive(Debug, Clone)]
pub struct PullRequest {
    pub number: i64,
    pub url: String,
    pub head_sha: String,
    pub base_ref: String,
    pub state: String,
    pub merged: bool,
    pub merge_commit_sha: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrustedReview {
    pub id: i64,
    pub state: ReviewVerdict,
    pub body: String,
    pub feedback: Vec<InlineComment>,
}

#[derive(Debug, Clone)]
pub enum ReviewOutcome {
    None,
    Approved(TrustedReview),
    ChangesRequested(TrustedReview),
    Commented(TrustedReview),
}

#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub checks: Vec<DeliveryCheck>,
    pub all_passed: bool,
    pub pending: bool,
    pub failed: bool,
    pub missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ReviewIdentity {
    kind: TrustedReviewerKind,
    id: u64,
}

#[derive(Debug, Clone)]
struct ReviewCandidate {
    review: TrustedReview,
    submitted_at: String,
}

pub struct GitHub {
    owner: String,
    name: String,
    program: OsString,
}

impl GitHub {
    pub fn new(owner: &str, name: &str) -> Result<Self> {
        let program = std::env::var_os("USINE_GH").unwrap_or_else(|| OsString::from("gh"));
        if program.is_empty() {
            return Err(Error::Forge {
                action: "select CLI",
                detail: "USINE_GH must not be empty".to_owned(),
            });
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
            program,
        })
    }

    pub fn push(&self, repository: &Path, candidate_sha: &str, branch: &str) -> Result<()> {
        if !crate::model::is_exact_sha(candidate_sha) {
            return Err(Error::GitPushRejected {
                detail: format!("candidate {candidate_sha} is not an exact SHA"),
            });
        }
        let refspec = format!("{candidate_sha}:refs/heads/{branch}");
        let output = Command::new("git")
            .arg("-C")
            .arg(repository)
            .args(["push", "origin", &refspec])
            .output()
            .map_err(|source| Error::Io {
                action: "push Candidate to task branch",
                path: "git".into(),
                source,
            })?;
        if !output.status.success() {
            return Err(Error::GitPushRejected {
                detail: bounded(&output.stderr, &output.stdout),
            });
        }
        Ok(())
    }

    pub fn ensure_pull_request(
        &self,
        branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> Result<PullRequest> {
        let existing = self.list_open_pull_requests(branch)?;
        let count = existing.len();
        if count == 1 {
            if let Some(pull_request) = existing.into_iter().next() {
                return Ok(pull_request);
            }
        } else if count > 1 {
            return Err(Error::AmbiguousPullRequest {
                branch: branch.to_owned(),
                count,
            });
        }

        let created = self.api(
            "POST",
            &format!("repos/{}/{}/pulls", self.owner, self.name),
            &[
                ("title", title.to_owned()),
                ("head", branch.to_owned()),
                ("base", base_branch.to_owned()),
                ("body", body.to_owned()),
            ],
        );
        match created {
            Ok(value) => parse_pull_request(&value),
            Err(error) => {
                // A lost response may still have created the PR. Probe the same
                // owner/branch identity before reporting an unknown effect.
                match self.list_open_pull_requests(branch) {
                    Ok(mut found) if found.len() == 1 => Ok(found.remove(0)),
                    Ok(found) if found.len() > 1 => Err(Error::AmbiguousPullRequest {
                        branch: branch.to_owned(),
                        count: found.len(),
                    }),
                    Ok(_) => Err(error),
                    Err(probe) => Err(Error::ForgeEffectUnknown {
                        action: "create pull request",
                        detail: format!("{error}; re-probe failed: {probe}"),
                    }),
                }
            }
        }
    }

    pub fn get_pull_request(&self, number: i64) -> Result<PullRequest> {
        let value = self.api(
            "GET",
            &format!("repos/{}/{}/pulls/{number}", self.owner, self.name),
            &[],
        )?;
        parse_pull_request(&value)
    }

    pub fn selected_checks(
        &self,
        head_sha: &str,
        selected: &[String],
        task_id: &str,
    ) -> Result<CheckOutcome> {
        let check_runs = self.api(
            "GET",
            &format!(
                "repos/{}/{}/commits/{head_sha}/check-runs?per_page={MAX_CHECK_PAGE}",
                self.owner, self.name
            ),
            &[],
        )?;
        let check_runs = check_runs
            .get("check_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Forge {
                action: "read check runs",
                detail: "response did not contain check_runs".to_owned(),
            })?;
        if check_runs.len() >= MAX_CHECK_PAGE {
            return Err(Error::CheckObservationOverflow {
                task_id: task_id.to_owned(),
            });
        }

        let statuses = self.api(
            "GET",
            &format!(
                "repos/{}/{}/commits/{head_sha}/statuses?per_page={MAX_CHECK_PAGE}",
                self.owner, self.name
            ),
            &[],
        )?;
        let statuses = statuses.as_array().ok_or_else(|| Error::Forge {
            action: "read commit statuses",
            detail: "response was not an array".to_owned(),
        })?;
        if statuses.len() >= MAX_CHECK_PAGE {
            return Err(Error::CheckObservationOverflow {
                task_id: task_id.to_owned(),
            });
        }

        let mut results = Vec::new();
        let mut pending = false;
        let mut failed = false;
        let mut missing = false;
        for name in selected {
            let check_run = latest_check_run(check_runs, name);
            let status = latest_commit_status(statuses, name);
            let result = match (check_run, status) {
                (Some(run), _) => check_run_result(name, run),
                (None, Some(status)) => commit_status_result(name, status),
                (None, None) => DeliveryCheck {
                    name: name.clone(),
                    state: "missing".to_owned(),
                    detail: Some("no check run or commit status at the PR head".to_owned()),
                },
            };
            match result.state.as_str() {
                "success" => {}
                "pending" => pending = true,
                "missing" => missing = true,
                _ => failed = true,
            }
            results.push(result);
        }

        Ok(CheckOutcome {
            all_passed: !pending && !failed && !missing,
            checks: results,
            pending,
            failed,
            missing,
        })
    }

    pub fn reviews(
        &self,
        number: i64,
        head_sha: &str,
        trusted: &[TrustedReviewer],
        task_id: &str,
    ) -> Result<ReviewOutcome> {
        let value = self.api(
            "GET",
            &format!(
                "repos/{}/{}/pulls/{number}/reviews?per_page={MAX_REVIEW_PAGE}",
                self.owner, self.name
            ),
            &[],
        )?;
        let reviews = value.as_array().ok_or_else(|| Error::Forge {
            action: "read native reviews",
            detail: "response was not an array".to_owned(),
        })?;
        if reviews.len() >= MAX_REVIEW_PAGE {
            return Err(Error::ReviewOverflow {
                task_id: task_id.to_owned(),
            });
        }

        let mut app_ids: HashMap<String, Option<u64>> = HashMap::new();
        let mut decisive: BTreeMap<ReviewIdentity, (String, i64, Option<ReviewCandidate>)> =
            BTreeMap::new();
        let mut commented: BTreeMap<ReviewIdentity, ReviewCandidate> = BTreeMap::new();
        for value in reviews {
            let Some(commit_id) = value.get("commit_id").and_then(Value::as_str) else {
                continue;
            };
            if commit_id != head_sha {
                continue;
            }
            let Some(state) = value.get("state").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = value.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let Some(identity) = self.trusted_identity(value, trusted, &mut app_ids)? else {
                continue;
            };
            let review_state = match parse_review_state(state) {
                Some(value) => Some(value),
                None if state == "DISMISSED" => None,
                None => continue,
            };
            let body = bounded_text(
                value.get("body").and_then(Value::as_str).unwrap_or(""),
                MAX_REVIEW_BODY_CHARS,
            );
            let submitted_at = value
                .get("submitted_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let candidate = review_state.map(|review_state| ReviewCandidate {
                review: TrustedReview {
                    id,
                    state: review_state,
                    body,
                    feedback: Vec::new(),
                },
                submitted_at: submitted_at.clone(),
            });
            if matches!(review_state, Some(ReviewVerdict::Commented)) {
                let Some(candidate) = candidate else {
                    continue;
                };
                let replace = commented.get(&identity).is_none_or(|existing| {
                    (candidate.submitted_at.as_str(), candidate.review.id)
                        > (existing.submitted_at.as_str(), existing.review.id)
                });
                if replace {
                    commented.insert(identity, candidate);
                }
                continue;
            }
            let replace = decisive
                .get(&identity)
                .is_none_or(|(existing_at, existing_id, _)| {
                    (submitted_at.as_str(), id) > (existing_at.as_str(), *existing_id)
                });
            if replace {
                decisive.insert(identity, (submitted_at, id, candidate));
            }
        }

        // A decisive review or dismissal for an identity governs that identity.
        // COMMENTED reviews are a fallback only when no trusted decisive review
        // exists at this exact head.
        for identity in decisive.keys() {
            commented.remove(identity);
        }
        let decisive_latest: Vec<ReviewCandidate> = decisive
            .into_values()
            .filter_map(|(_, _, candidate)| candidate)
            .collect();
        let commented_latest: Vec<ReviewCandidate> = commented.into_values().collect();
        let pick = |candidates: &[ReviewCandidate], wanted: ReviewVerdict| {
            candidates
                .iter()
                .filter(|candidate| candidate.review.state == wanted)
                .max_by(|left, right| {
                    (left.submitted_at.as_str(), left.review.id)
                        .cmp(&(right.submitted_at.as_str(), right.review.id))
                })
                .cloned()
        };

        let selected =
            if let Some(candidate) = pick(&decisive_latest, ReviewVerdict::ChangesRequested) {
                Some(candidate)
            } else if let Some(candidate) = pick(&decisive_latest, ReviewVerdict::Approved) {
                Some(candidate)
            } else {
                pick(&commented_latest, ReviewVerdict::Commented)
            };
        let Some(mut candidate) = selected else {
            return Ok(ReviewOutcome::None);
        };
        if candidate.review.state != ReviewVerdict::Approved {
            candidate.review.feedback =
                self.review_comments(number, head_sha, candidate.review.id, task_id)?;
        }
        Ok(match candidate.review.state {
            ReviewVerdict::Approved => ReviewOutcome::Approved(candidate.review),
            ReviewVerdict::ChangesRequested => ReviewOutcome::ChangesRequested(candidate.review),
            ReviewVerdict::Commented => ReviewOutcome::Commented(candidate.review),
        })
    }

    pub fn publish_approval(&self, number: i64, marker: &str, body: &str) -> Result<()> {
        let existing = self.list_issue_comments(number)?;
        if existing.iter().any(|comment| {
            comment
                .get("body")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(marker))
        }) {
            return Ok(());
        }
        let posted = self.api(
            "POST",
            &format!(
                "repos/{}/{}/issues/{number}/comments",
                self.owner, self.name
            ),
            &[("body", body.to_owned())],
        );
        let Err(error) = posted else {
            return Ok(());
        };
        match self.list_issue_comments(number) {
            Ok(comments)
                if comments.iter().any(|comment| {
                    comment
                        .get("body")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(marker))
                }) =>
            {
                Ok(())
            }
            Ok(_) => Err(error),
            Err(probe) => Err(Error::ForgeEffectUnknown {
                action: "publish approval evidence",
                detail: format!("{error}; re-probe failed: {probe}"),
            }),
        }
    }

    pub fn merge(&self, number: i64, expected_head: &str, merge_method: &str) -> Result<String> {
        let value = self
            .api(
                "PUT",
                &format!("repos/{}/{}/pulls/{number}/merge", self.owner, self.name),
                &[
                    ("sha", expected_head.to_owned()),
                    ("merge_method", merge_method.to_owned()),
                ],
            )
            .map_err(|error| Error::MergeRefused {
                detail: error.to_string(),
            })?;
        let merged = value.get("merged").and_then(Value::as_bool) == Some(true);
        let sha = value
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !merged || !crate::model::is_exact_sha(&sha) {
            return Err(Error::MergeRefused {
                detail: bounded_text(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("GitHub did not report an exact merge commit"),
                    MAX_API_DETAIL,
                ),
            });
        }
        Ok(sha)
    }

    fn list_open_pull_requests(&self, branch: &str) -> Result<Vec<PullRequest>> {
        let head = format!("{}:{branch}", self.owner);
        let value = self.api(
            "GET",
            &format!(
                "repos/{}/{}/pulls?head={head}&state=open",
                self.owner, self.name
            ),
            &[],
        )?;
        let values = value.as_array().ok_or_else(|| Error::Forge {
            action: "list pull requests",
            detail: "response was not an array".to_owned(),
        })?;
        values.iter().map(parse_pull_request).collect()
    }

    fn list_issue_comments(&self, number: i64) -> Result<Vec<Value>> {
        let value = self.api(
            "GET",
            &format!(
                "repos/{}/{}/issues/{number}/comments?per_page={MAX_REVIEW_PAGE}",
                self.owner, self.name
            ),
            &[],
        )?;
        let comments = value.as_array().cloned().ok_or_else(|| Error::Forge {
            action: "list pull request comments",
            detail: "response was not an array".to_owned(),
        })?;
        if comments.len() >= MAX_REVIEW_PAGE {
            return Err(Error::Forge {
                action: "list pull request comments",
                detail: "comment page exceeded the bound; refusing ambiguous approval evidence"
                    .to_owned(),
            });
        }
        Ok(comments)
    }

    fn review_comments(
        &self,
        number: i64,
        head_sha: &str,
        review_id: i64,
        task_id: &str,
    ) -> Result<Vec<InlineComment>> {
        let value = self.api(
            "GET",
            &format!(
                "repos/{}/{}/pulls/{number}/comments?per_page={MAX_REVIEW_PAGE}",
                self.owner, self.name
            ),
            &[],
        )?;
        let comments = value.as_array().ok_or_else(|| Error::Forge {
            action: "read inline review comments",
            detail: "response was not an array".to_owned(),
        })?;
        if comments.len() >= MAX_REVIEW_PAGE {
            return Err(Error::ReviewFeedbackOverflow {
                task_id: task_id.to_owned(),
                review_id,
            });
        }
        let mut feedback = Vec::new();
        for comment in comments {
            if comment
                .get("pull_request_review_id")
                .and_then(Value::as_i64)
                != Some(review_id)
            {
                continue;
            }
            if comment.get("commit_id").and_then(Value::as_str) != Some(head_sha) {
                continue;
            }
            let Some(id) = comment.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let path = comment
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let line = comment
                .get("line")
                .and_then(Value::as_i64)
                .or_else(|| comment.get("original_line").and_then(Value::as_i64));
            let body = bounded_text(
                comment.get("body").and_then(Value::as_str).unwrap_or(""),
                MAX_FEEDBACK_BODY_CHARS,
            );
            if body.trim().is_empty() {
                continue;
            }
            feedback.push(InlineComment {
                id,
                path,
                line,
                body,
            });
            if feedback.len() == MAX_FEEDBACK_COMMENTS {
                break;
            }
        }
        Ok(feedback)
    }

    fn trusted_identity(
        &self,
        review: &Value,
        trusted: &[TrustedReviewer],
        app_ids: &mut HashMap<String, Option<u64>>,
    ) -> Result<Option<ReviewIdentity>> {
        let user = review.get("user");
        let user_id = user.and_then(|user| user.get("id")).and_then(Value::as_u64);
        let user_login = user
            .and_then(|user| user.get("login"))
            .and_then(Value::as_str);
        let user_type = user
            .and_then(|user| user.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let app_id = review
            .get("performed_via_github_app")
            .and_then(|app| app.get("id"))
            .and_then(Value::as_u64);

        for entry in trusted {
            match entry.kind {
                TrustedReviewerKind::User => {
                    if user_type == "User" && user_id == Some(entry.id) {
                        return Ok(Some(ReviewIdentity {
                            kind: entry.kind,
                            id: entry.id,
                        }));
                    }
                }
                TrustedReviewerKind::Bot => {
                    if user_type == "Bot"
                        && user_id == Some(entry.id)
                        && entry.login.as_deref() == user_login
                    {
                        return Ok(Some(ReviewIdentity {
                            kind: entry.kind,
                            id: entry.id,
                        }));
                    }
                }
                TrustedReviewerKind::App => {
                    if app_id == Some(entry.id) {
                        return Ok(Some(ReviewIdentity {
                            kind: entry.kind,
                            id: entry.id,
                        }));
                    }
                    let Some(expected_login) = entry.login.as_deref() else {
                        continue;
                    };
                    if user_type != "Bot" || user_login != Some(expected_login) {
                        continue;
                    }
                    let Some(slug) = expected_login.strip_suffix("[bot]") else {
                        continue;
                    };
                    if slug.is_empty() {
                        continue;
                    }
                    let resolved = if let Some(cached) = app_ids.get(slug) {
                        *cached
                    } else {
                        let value = self.api("GET", &format!("apps/{slug}"), &[])?;
                        let id = value.get("id").and_then(Value::as_u64);
                        app_ids.insert(slug.to_owned(), id);
                        id
                    };
                    if resolved == Some(entry.id) {
                        return Ok(Some(ReviewIdentity {
                            kind: entry.kind,
                            id: entry.id,
                        }));
                    }
                }
            }
        }
        Ok(None)
    }

    fn api(&self, method: &str, endpoint: &str, fields: &[(&str, String)]) -> Result<Value> {
        let mut command = Command::new(&self.program);
        command.args(["api", "--method", method, endpoint]);
        for (key, value) in fields {
            command.arg("-f").arg(format!("{key}={value}"));
        }
        let output = command.output().map_err(|source| Error::Io {
            action: "run GitHub API CLI",
            path: self.program.clone().into(),
            source,
        })?;
        if !output.status.success() {
            return Err(Error::Forge {
                action: "API request",
                detail: bounded(&output.stderr, &output.stdout),
            });
        }
        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&output.stdout).map_err(|source| Error::Json {
            action: "decode GitHub API response",
            path: "<gh stdout>".into(),
            source,
        })
    }
}

fn parse_pull_request(value: &Value) -> Result<PullRequest> {
    let number = value
        .get("number")
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::Forge {
            action: "read pull request",
            detail: "response did not contain a numeric pull request number".to_owned(),
        })?;
    let head_sha = value
        .get("head")
        .and_then(|head| head.get("sha"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Forge {
            action: "read pull request",
            detail: "response did not contain head.sha".to_owned(),
        })?
        .to_owned();
    let base_ref = value
        .get("base")
        .and_then(|base| base.get("ref"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let state = value
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let url = value
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let merged = value.get("merged").and_then(Value::as_bool) == Some(true);
    let merge_commit_sha = value
        .get("merge_commit_sha")
        .and_then(Value::as_str)
        .filter(|sha| crate::model::is_exact_sha(sha))
        .map(str::to_owned);
    Ok(PullRequest {
        number,
        url,
        head_sha,
        base_ref,
        state,
        merged,
        merge_commit_sha,
    })
}

fn latest_check_run<'a>(runs: &'a [Value], name: &str) -> Option<&'a Value> {
    runs.iter()
        .filter(|run| run.get("name").and_then(Value::as_str) == Some(name))
        .max_by_key(|run| run.get("id").and_then(Value::as_i64).unwrap_or(i64::MIN))
}

fn latest_commit_status<'a>(statuses: &'a [Value], name: &str) -> Option<&'a Value> {
    statuses
        .iter()
        .filter(|status| status.get("context").and_then(Value::as_str) == Some(name))
        .max_by_key(|status| status.get("id").and_then(Value::as_i64).unwrap_or(i64::MIN))
}

fn check_run_result(name: &str, run: &Value) -> DeliveryCheck {
    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let conclusion = run.get("conclusion").and_then(Value::as_str);
    let state = if status != "completed" {
        "pending"
    } else if conclusion == Some("success") {
        "success"
    } else {
        "failure"
    };
    DeliveryCheck {
        name: name.to_owned(),
        state: state.to_owned(),
        detail: Some(format!(
            "check run {}: {status}/{}",
            run.get("id").and_then(Value::as_i64).unwrap_or(0),
            conclusion.unwrap_or("none")
        )),
    }
}

fn commit_status_result(name: &str, status: &Value) -> DeliveryCheck {
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let normalized = match state {
        "success" => "success",
        "pending" => "pending",
        _ => "failure",
    };
    DeliveryCheck {
        name: name.to_owned(),
        state: normalized.to_owned(),
        detail: Some(format!(
            "commit status {}: {state}",
            status.get("id").and_then(Value::as_i64).unwrap_or(0)
        )),
    }
}

fn parse_review_state(value: &str) -> Option<ReviewVerdict> {
    match value {
        "APPROVED" => Some(ReviewVerdict::Approved),
        "CHANGES_REQUESTED" => Some(ReviewVerdict::ChangesRequested),
        "COMMENTED" => Some(ReviewVerdict::Commented),
        _ => None,
    }
}

fn bounded_text(value: &str, max_chars: usize) -> String {
    let trimmed = value.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut bounded: String = trimmed.chars().take(max_chars).collect();
    bounded.push_str("\n[truncated]");
    bounded
}

fn bounded(stderr: &[u8], stdout: &[u8]) -> String {
    let mut detail = String::from_utf8_lossy(stderr).trim().to_owned();
    if detail.is_empty() {
        detail = String::from_utf8_lossy(stdout).trim().to_owned();
    }
    bounded_text(&detail, MAX_API_DETAIL)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use serde_json::json;

    #[test]
    fn selected_check_state_is_latest_by_numeric_id() {
        let runs = vec![
            json!({"id": 1, "name": "Verify", "status": "completed", "conclusion": "failure"}),
            json!({"id": 2, "name": "Verify", "status": "completed", "conclusion": "success"}),
        ];
        let run = latest_check_run(&runs, "Verify").expect("run");
        assert_eq!(check_run_result("Verify", run).state, "success");
    }

    #[test]
    fn review_state_mapping_is_explicit() {
        assert_eq!(
            parse_review_state("APPROVED"),
            Some(ReviewVerdict::Approved)
        );
        assert_eq!(
            parse_review_state("CHANGES_REQUESTED"),
            Some(ReviewVerdict::ChangesRequested)
        );
        assert_eq!(
            parse_review_state("COMMENTED"),
            Some(ReviewVerdict::Commented)
        );
        assert_eq!(parse_review_state("DISMISSED"), None);
    }

    #[test]
    fn bounded_text_marks_truncation() {
        let text = bounded_text(&"a".repeat(100), 10);
        assert!(text.starts_with("aaaaaaaaaa"));
        assert!(text.ends_with("[truncated]"));
    }

    #[test]
    fn api_field_map_is_stable() {
        let mut fields = serde_json::Map::new();
        fields.insert("sha".to_owned(), Value::String("abc".to_owned()));
        assert_eq!(Value::Object(fields)["sha"], "abc");
    }
}
