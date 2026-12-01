use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, LINK, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use url::Url;

use crate::error::{Error, Result};
const TOKEN_ENV: &str = "USINE_GITHUB_TOKEN";
const DEFAULT_API_URL: &str = "https://api.github.com";
const MAX_ERROR_BODY: usize = 4096;

/// Classify a failed HTTP operation without hiding permanent request faults.
///
/// Connection, timeout, and body-transfer failures can succeed on a later
/// attempt. A request that cannot be built, a refused redirect, a status error,
/// or a malformed response body is not retryable.
fn request_error(error: reqwest::Error) -> Error {
    let message = format!("GitHub request failed: {error}");
    if error.is_builder() || error.is_redirect() || error.is_status() || error.is_decode() {
        Error::internal(message)
    } else {
        Error::transient(message)
    }
}

/// One observed native GitHub review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewObservation {
    pub id: i64,
    pub sha: String,
    pub state: String,
    pub author: String,
    pub body: String,
    pub submitted_at: Option<String>,
}

/// One observed inline review comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewCommentObservation {
    pub id: i64,
    pub review_id: Option<i64>,
    pub sha: String,
    pub author: String,
    pub path: String,
    pub line: Option<i64>,
    pub body: String,
}

/// One observed GitHub check run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckObservation {
    pub id: i64,
    /// The check suite groups the runs of one workflow run. A rerun keeps the
    /// suite but replaces the runs, while an independent workflow gets its own
    /// suite. Zero means GitHub supplied no suite identity.
    pub check_suite_id: i64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

/// One observed pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestObservation {
    pub number: i64,
    pub url: String,
    pub state: String,
    pub merged: bool,
    /// Commit GitHub actually placed on the base branch for a merged pull
    /// request, including the generated squash or rebase commit.
    pub merge_commit_sha: Option<String>,
    pub head_sha: String,
    pub head_ref: String,
    pub base_branch: String,
    /// Commit the pull request's base branch advanced to when observed.
    pub base_sha: String,
    /// GitHub's mergeability verdict for the exact observed head and base.
    ///
    /// `behind` and `dirty` are recoverable synchronization events rather than
    /// delivery failures. GitHub computes the value asynchronously, so it may
    /// be absent or `unknown` on a fresh observation.
    pub mergeable_state: Option<String>,
}

/// Thin typed client for the six GitHub REST endpoints Usine needs.
#[derive(Clone)]
pub struct GitHubClient {
    http: Client,
    api_url: String,
    token: String,
}

impl GitHubClient {
    /// Build a client from host environment variables.
    ///
    /// The token is held only in daemon memory and never written to a guest,
    /// command-line argument, or repository Git configuration.
    pub fn from_environment() -> Result<Option<Self>> {
        let token = std::env::var(TOKEN_ENV)
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        let Some(token) = token else {
            return Ok(None);
        };
        Ok(Some(Self::new(DEFAULT_API_URL.to_owned(), token)?))
    }

    pub(crate) fn new(api_url: String, token: String) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| Error::internal(format!("cannot start GitHub client: {error}")))?;
        Ok(Self {
            http,
            api_url: api_url.trim_end_matches('/').to_owned(),
            token,
        })
    }

    fn headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            "usine"
                .parse()
                .map_err(|_| Error::internal("cannot build the GitHub user-agent header"))?,
        );
        headers.insert(
            ACCEPT,
            "application/vnd.github+json"
                .parse()
                .map_err(|_| Error::internal("cannot build the GitHub accept header"))?,
        );
        let authorization = format!("Bearer {}", self.token);
        headers.insert(
            AUTHORIZATION,
            authorization
                .parse()
                .map_err(|_| Error::internal("GitHub token is not a valid header value"))?,
        );
        Ok(headers)
    }

    fn repository_url(&self, owner: &str, name: &str, suffix: &str) -> String {
        format!("{}/repos/{owner}/{name}{suffix}", self.api_url)
    }

    pub async fn find_open_pull_request(
        &self,
        owner: &str,
        name: &str,
        branch: &str,
        base_branch: &str,
    ) -> Result<Option<PullRequestObservation>> {
        let mut url = Url::parse(&self.repository_url(owner, name, "/pulls"))
            .map_err(|error| Error::internal(format!("cannot build GitHub URL: {error}")))?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{owner}:{branch}"))
            .append_pair("base", base_branch)
            .append_pair("per_page", "100");
        let pulls = self.paged_array::<PullRequestJson>(url.as_str()).await?;
        Ok(pulls
            .into_iter()
            .find(|pull| {
                pull.state == "open"
                    && pull.head.reference == branch
                    && pull.base.reference == base_branch
            })
            .map(PullRequestJson::into_observation))
    }

    pub async fn create_pull_request(
        &self,
        owner: &str,
        name: &str,
        branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> Result<PullRequestObservation> {
        let url = self.repository_url(owner, name, "/pulls");
        let body = serde_json::json!({
            "title": title,
            "head": branch,
            "base": base_branch,
            "body": body,
        });
        let response = self
            .http
            .post(url)
            .headers(self.headers()?)
            .json(&body)
            .send()
            .await
            .map_err(request_error)?;
        let pull = self.decode::<PullRequestJson>(response).await?;
        Ok(pull.into_observation())
    }

    pub async fn update_pull_request(
        &self,
        owner: &str,
        name: &str,
        number: i64,
        title: &str,
        body: &str,
    ) -> Result<PullRequestObservation> {
        let url = self.repository_url(owner, name, &format!("/pulls/{number}"));
        let payload = serde_json::json!({
            "title": title,
            "body": body,
        });
        let response = self
            .http
            .patch(url)
            .headers(self.headers()?)
            .json(&payload)
            .send()
            .await
            .map_err(request_error)?;
        let pull = self.decode::<PullRequestJson>(response).await?;
        Ok(pull.into_observation())
    }

    pub async fn get_pull_request(
        &self,
        owner: &str,
        name: &str,
        number: i64,
    ) -> Result<PullRequestObservation> {
        let url = self.repository_url(owner, name, &format!("/pulls/{number}"));
        let response = self
            .http
            .get(url)
            .headers(self.headers()?)
            .send()
            .await
            .map_err(request_error)?;
        let pull = self.decode::<PullRequestJson>(response).await?;
        Ok(pull.into_observation())
    }

    pub async fn list_reviews(
        &self,
        owner: &str,
        name: &str,
        number: i64,
    ) -> Result<Vec<ReviewObservation>> {
        let mut url =
            Url::parse(&self.repository_url(owner, name, &format!("/pulls/{number}/reviews")))
                .map_err(|error| Error::internal(format!("cannot build GitHub URL: {error}")))?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let reviews = self.paged_array::<ReviewJson>(url.as_str()).await?;
        Ok(reviews
            .into_iter()
            .map(|review| ReviewObservation {
                id: review.id,
                sha: review.commit_id,
                state: review.state,
                author: review.user.login,
                body: review.body.unwrap_or_default(),
                submitted_at: review.submitted_at,
            })
            .collect())
    }

    /// List every inline review comment on a pull request.
    ///
    /// Each comment keeps its exact review and commit identity so repair
    /// feedback can exclude bystander reviews and comments on older heads.
    pub async fn list_review_comments(
        &self,
        owner: &str,
        name: &str,
        number: i64,
    ) -> Result<Vec<ReviewCommentObservation>> {
        let mut url =
            Url::parse(&self.repository_url(owner, name, &format!("/pulls/{number}/comments")))
                .map_err(|error| Error::internal(format!("cannot build GitHub URL: {error}")))?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let comments = self.paged_array::<ReviewCommentJson>(url.as_str()).await?;
        Ok(comments
            .into_iter()
            .map(|comment| ReviewCommentObservation {
                id: comment.id,
                review_id: comment.pull_request_review_id,
                sha: comment.commit_id,
                author: comment.user.login,
                path: comment.path,
                line: comment.line,
                body: comment.body,
            })
            .collect())
    }

    pub async fn list_check_runs(
        &self,
        owner: &str,
        name: &str,
        sha: &str,
    ) -> Result<Vec<CheckObservation>> {
        let mut url =
            Url::parse(&self.repository_url(owner, name, &format!("/commits/{sha}/check-runs")))
                .map_err(|error| Error::internal(format!("cannot build GitHub URL: {error}")))?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let mut runs = Vec::new();
        let mut next = Some(url.to_string());
        while let Some(page_url) = next {
            let response = self
                .http
                .get(page_url)
                .headers(self.headers()?)
                .send()
                .await
                .map_err(request_error)?;
            let link = self.authorized_next(response.headers())?;
            let page = self.decode::<CheckRunsPage>(response).await?;
            runs.extend(page.check_runs.into_iter().map(|run| {
                CheckObservation {
                    id: run.id,
                    check_suite_id: run
                        .check_suite
                        .map(|suite| suite.id)
                        .or(run.check_suite_id)
                        .unwrap_or_default(),
                    name: run.name,
                    status: run.status,
                    conclusion: run.conclusion,
                }
            }));
            next = link;
        }
        Ok(runs)
    }

    /// Merge one pull request with the configured integration method.
    ///
    /// Returns the commit GitHub placed on the base branch. A success response
    /// without a readable SHA is ambiguous and must be resolved by observation,
    /// never treated as integrated evidence.
    pub async fn merge_pull_request(
        &self,
        owner: &str,
        name: &str,
        number: i64,
        expected_sha: &str,
        merge_method: crate::store::MergeMethod,
    ) -> Result<String> {
        let url = self.repository_url(owner, name, &format!("/pulls/{number}/merge"));
        let body = serde_json::json!({
            "sha": expected_sha,
            "merge_method": merge_method.as_str(),
        });
        let response = self
            .http
            .put(url)
            .headers(self.headers()?)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                Error::ambiguous(format!("GitHub merge response was not received: {error}"))
            })?;
        let status = response.status();
        if status.is_success() {
            let bytes = response.bytes().await.unwrap_or_default();
            let sha = serde_json::from_slice::<MergeResponseJson>(&bytes)
                .ok()
                .and_then(|response| response.sha)
                .filter(|sha| !sha.is_empty());
            return sha.ok_or_else(|| {
                Error::ambiguous(format!(
                    "GitHub merged pull request #{number} without a readable integrated commit"
                ))
            });
        }
        if status.is_server_error() {
            let error = self.status_error(response).await;
            return Err(Error::ambiguous(format!(
                "GitHub merge response was ambiguous: {error}"
            )));
        }
        Err(self.status_error(response).await)
    }

    async fn paged_array<T: for<'de> Deserialize<'de>>(&self, first: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut next = Some(first.to_owned());
        while let Some(page_url) = next {
            let response = self
                .http
                .get(page_url)
                .headers(self.headers()?)
                .send()
                .await
                .map_err(request_error)?;
            let link = self.authorized_next(response.headers())?;
            let page = self.decode::<Vec<T>>(response).await?;
            items.extend(page);
            next = link;
        }
        Ok(items)
    }

    /// Follow only `Link` continuations that stay at the configured API origin.
    ///
    /// The GitHub token is attached to every request, so a foreign origin in a
    /// `Link` header must be rejected before any request is sent.
    fn authorized_next(&self, headers: &HeaderMap) -> Result<Option<String>> {
        let Some(next) = next_link(headers)? else {
            return Ok(None);
        };
        let base = Url::parse(&self.api_url)
            .map_err(|error| Error::internal(format!("cannot parse GitHub API URL: {error}")))?;
        let candidate = Url::parse(&next).map_err(|error| {
            Error::internal(format!("GitHub returned an invalid next link: {error}"))
        })?;
        if base.scheme() != candidate.scheme()
            || base.host_str() != candidate.host_str()
            || base.port_or_known_default() != candidate.port_or_known_default()
        {
            return Err(Error::internal(format!(
                "GitHub pagination left the configured API origin: {next}"
            )));
        }
        Ok(Some(candidate.to_string()))
    }

    async fn decode<T: for<'de> Deserialize<'de>>(&self, response: Response) -> Result<T> {
        let status = response.status();
        if !status.is_success() {
            return Err(self.status_error(response).await);
        }
        let bytes = response.bytes().await.map_err(request_error)?;
        serde_json::from_slice::<T>(&bytes).map_err(|error| {
            let body = String::from_utf8_lossy(&bytes);
            let body = body.chars().take(MAX_ERROR_BODY).collect::<String>();
            Error::internal(format!("cannot decode GitHub response: {error}: {body}"))
        })
    }

    async fn status_error(&self, response: Response) -> Error {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let mut body = body.chars().take(MAX_ERROR_BODY).collect::<String>();
        if body.is_empty() {
            body = "no response body".to_owned();
        }
        let message = format!("GitHub returned {status}: {body}");
        match status {
            StatusCode::NOT_FOUND => Error::not_found(message),
            StatusCode::CONFLICT | StatusCode::METHOD_NOT_ALLOWED => Error::conflict(message),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Error::unavailable(message),
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
                Error::transient(message)
            }
            _ if status.is_server_error() => Error::transient(message),
            _ => Error::internal(message),
        }
    }
}

/// Read the standard `Link` header's `rel="next"` target.
///
/// GitHub omits the header entirely when the response is complete. A present
/// but unreadable header is therefore distinct from a last page, and must not
/// turn a partial listing into an empty continuation. Every header value is
/// parsed so a malformed value cannot hide a valid pagination target.
pub fn next_link(headers: &HeaderMap) -> Result<Option<String>> {
    let mut next = None;
    for value in headers.get_all(LINK) {
        let value = value
            .to_str()
            .map_err(|_| Error::internal("GitHub returned a Link header that is not valid text"))?;
        let links = parse_link_header::parse_with_rel(value).map_err(|error| {
            Error::internal(format!("cannot parse the GitHub Link header: {error}"))
        })?;
        if links
            .keys()
            .any(|relationship| relationship.trim().is_empty())
        {
            return Err(Error::internal(
                "GitHub returned a Link header with an empty relationship",
            ));
        }
        let Some(link) = links.get("next") else {
            continue;
        };
        if let Some(existing) = &next {
            if existing != &link.raw_uri {
                return Err(Error::internal(
                    "GitHub returned conflicting pagination next links",
                ));
            }
        } else {
            next = Some(link.raw_uri.clone());
        }
    }
    Ok(next)
}

#[derive(Debug, Deserialize)]
struct UserJson {
    login: String,
}

#[derive(Debug, Deserialize)]
struct RefJson {
    #[serde(default)]
    sha: String,
    #[serde(rename = "ref")]
    reference: String,
}

#[derive(Debug, Deserialize)]
struct PullRequestJson {
    number: i64,
    html_url: String,
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merge_commit_sha: Option<String>,
    #[serde(default)]
    mergeable_state: Option<String>,
    head: RefJson,
    base: RefJson,
}

#[derive(Debug, Deserialize)]
struct MergeResponseJson {
    #[serde(default)]
    sha: Option<String>,
}

impl PullRequestJson {
    fn into_observation(self) -> PullRequestObservation {
        PullRequestObservation {
            number: self.number,
            url: self.html_url,
            state: self.state,
            merged: self.merged,
            merge_commit_sha: self.merge_commit_sha,
            head_sha: self.head.sha,
            head_ref: self.head.reference,
            base_branch: self.base.reference,
            base_sha: self.base.sha,
            mergeable_state: self.mergeable_state,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ReviewJson {
    id: i64,
    commit_id: String,
    state: String,
    body: Option<String>,
    submitted_at: Option<String>,
    user: UserJson,
}

#[derive(Debug, Deserialize)]
struct ReviewCommentJson {
    id: i64,
    pull_request_review_id: Option<i64>,
    commit_id: String,
    path: String,
    line: Option<i64>,
    body: String,
    user: UserJson,
}

#[derive(Debug, Deserialize)]
struct CheckRunsPage {
    #[serde(default)]
    check_runs: Vec<CheckRunJson>,
}

#[derive(Debug, Deserialize)]
struct CheckRunJson {
    id: i64,
    #[serde(default)]
    check_suite: Option<CheckSuiteJson>,
    #[serde(default)]
    check_suite_id: Option<i64>,
    name: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CheckSuiteJson {
    id: i64,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::{GitHubClient, next_link, request_error};

    #[derive(Clone)]
    struct Stub {
        base: Arc<Mutex<String>>,
        review_pages: Arc<Mutex<usize>>,
        check_pages: Arc<Mutex<usize>>,
    }

    async fn reviews(State(stub): State<Stub>) -> impl IntoResponse {
        let mut calls = stub.review_pages.lock().expect("review pages");
        *calls += 1;
        let page = *calls;
        let base = stub.base.lock().expect("base").clone();
        let body = if page == 1 {
            json!([{
                "id": 1,
                "commit_id": "2222222222222222222222222222222222222222",
                "state": "PENDING",
                "body": null,
                "submitted_at": null,
                "user": { "login": "compte-rendu[bot]", "type": "Bot" }
            }])
        } else {
            json!([{
                "id": 2,
                "commit_id": "2222222222222222222222222222222222222222",
                "state": "APPROVED",
                "body": "cleared",
                "submitted_at": "2026-01-02T03:04:05Z",
                "user": { "login": "compte-rendu[bot]", "type": "Bot" }
            }])
        };
        let mut headers = HeaderMap::new();
        if page == 1 {
            let link = format!(
                "<{base}/repos/o/r/pulls/1/reviews?page=2>; rel=\"next\", <{base}/repos/o/r/pulls/1/reviews?page=2>; rel=\"last\""
            );
            headers.insert("link", HeaderValue::from_str(&link).expect("link header"));
        }
        (StatusCode::OK, headers, Json::<Value>(body))
    }

    async fn checks(State(stub): State<Stub>) -> impl IntoResponse {
        let mut calls = stub.check_pages.lock().expect("check pages");
        *calls += 1;
        let page = *calls;
        let base = stub.base.lock().expect("base").clone();
        let body = if page == 1 {
            json!({ "check_runs": [{
                "id": 10,
                "check_suite": { "id": 100 },
                "name": "compte-rendu",
                "status": "completed",
                "conclusion": "success"
            }] })
        } else {
            json!({ "check_runs": [{
                "id": 11,
                "name": "project",
                "status": "completed",
                "conclusion": "success"
            }] })
        };
        let mut headers = HeaderMap::new();
        if page == 1 {
            let link = format!(
                "<{base}/repos/o/r/commits/2222222222222222222222222222222222222222/check-runs?page=2>; rel=\"next\""
            );
            headers.insert("link", HeaderValue::from_str(&link).expect("link header"));
        }
        (StatusCode::OK, headers, Json::<Value>(body))
    }

    async fn malformed_reviews() -> impl IntoResponse {
        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_static("</repos/o/r/pulls/1/reviews?page=2>; rel="),
        );
        (
            StatusCode::OK,
            headers,
            Json(json!([{
                "id": 1,
                "commit_id": "2222222222222222222222222222222222222222",
                "state": "APPROVED",
                "body": "looks complete",
                "submitted_at": "2026-01-02T03:04:05Z",
                "user": { "login": "compte-rendu[bot]", "type": "Bot" }
            }])),
        )
    }

    async fn unavailable_pull() -> impl IntoResponse {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "message": "pull requests unavailable" })),
        )
    }

    async fn malformed_pull() -> (StatusCode, &'static str) {
        (StatusCode::OK, "not a pull request")
    }

    #[test]
    fn parses_standard_next_links() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_str(
                "<https://api.github.com/a?page=2>; rel=\"next\", <https://api.github.com/a?page=9>; rel=\"last\"",
            )
            .expect("link"),
        );
        assert_eq!(
            next_link(&headers).expect("parsed link"),
            Some("https://api.github.com/a?page=2".to_owned())
        );
    }

    #[test]
    fn missing_or_final_link_headers_are_complete() {
        assert_eq!(next_link(&HeaderMap::new()).expect("missing link"), None);

        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_str("<https://api.github.com/a?page=1>; rel=\"first\"")
                .expect("link"),
        );
        assert_eq!(
            next_link(&headers).expect("final page"),
            None,
            "a present header without rel=next is a complete final page"
        );
    }

    #[test]
    fn an_empty_link_relationship_is_malformed() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_static("<https://api.github.com/a?page=2>; rel="),
        );
        assert!(
            next_link(&headers).is_err(),
            "an empty rel key must not look like a completed listing"
        );
    }

    #[test]
    fn malformed_link_headers_fail_instead_of_ending_the_listing() {
        for value in [
            "not a link header",
            "<https://api.github.com/a?page=2>; rel",
            "<https://api.github.com/a?page=2>; rel=",
            "<>; rel=\"next\"",
            "",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("link", HeaderValue::from_str(value).expect("link"));
            assert!(
                next_link(&headers).is_err(),
                "{value:?} must not be treated as a completed listing"
            );
        }
    }

    #[test]
    fn rejects_pagination_that_leaves_the_configured_api_origin() {
        let client =
            GitHubClient::new("https://api.github.com".to_owned(), "test-token".to_owned())
                .expect("client");
        let mut headers = HeaderMap::new();
        headers.insert(
            "link",
            HeaderValue::from_str("<https://evil.example/reviews?page=2>; rel=\"next\"")
                .expect("link"),
        );
        assert!(client.authorized_next(&headers).is_err());

        headers.insert(
            "link",
            HeaderValue::from_str("<https://api.github.com/reviews?page=2>; rel=\"next\"")
                .expect("link"),
        );
        assert_eq!(
            client.authorized_next(&headers).expect("same origin"),
            Some("https://api.github.com/reviews?page=2".to_owned())
        );
    }

    #[tokio::test]
    async fn a_malformed_pagination_link_fails_instead_of_ending_the_listing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let base = format!("http://{address}");
        let router = Router::new().route("/repos/o/r/pulls/1/reviews", get(malformed_reviews));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("stub server");
        });

        let client = GitHubClient::new(base, "test-token".to_owned()).expect("client");
        let error = client
            .list_reviews("o", "r", 1)
            .await
            .expect_err("a partial review listing must not look complete");
        assert!(
            error.to_string().contains("Link header"),
            "unexpected error: {error}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn paginates_reviews_and_checks_completely() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let base = format!("http://{address}");
        let stub = Stub {
            base: Arc::new(Mutex::new(base.clone())),
            review_pages: Arc::new(Mutex::new(0)),
            check_pages: Arc::new(Mutex::new(0)),
        };
        let router = Router::new()
            .route("/repos/o/r/pulls/1/reviews", get(reviews))
            .route(
                "/repos/o/r/commits/2222222222222222222222222222222222222222/check-runs",
                get(checks),
            )
            .with_state(stub);
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("stub server");
        });

        let client = GitHubClient::new(base, "test-token".to_owned()).expect("client");
        let reviews = client.list_reviews("o", "r", 1).await.expect("reviews");
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[1].state, "APPROVED");
        assert_eq!(reviews[1].author, "compte-rendu[bot]");
        assert_eq!(
            reviews[1].submitted_at.as_deref(),
            Some("2026-01-02T03:04:05Z")
        );
        let checks = client
            .list_check_runs("o", "r", "2222222222222222222222222222222222222222")
            .await
            .expect("checks");
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].check_suite_id, 100);
        assert_eq!(checks[1].name, "project");
        server.abort();
    }

    #[tokio::test]
    async fn reads_retry_service_failures_but_not_malformed_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let base = format!("http://{address}");
        let router = Router::new()
            .route("/repos/o/r/pulls/1", get(unavailable_pull))
            .route("/repos/o/r/pulls/2", get(malformed_pull));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("stub server");
        });

        let client = GitHubClient::new(base, "test-token".to_owned()).expect("client");
        let unavailable = client
            .get_pull_request("o", "r", 1)
            .await
            .expect_err("a service failure is not a completed read");
        assert!(unavailable.is_transient(), "{unavailable}");
        let malformed = client
            .get_pull_request("o", "r", 2)
            .await
            .expect_err("a malformed response is not a completed read");
        assert!(
            !malformed.is_transient(),
            "a permanently malformed response must not be retried: {malformed}"
        );

        let closed = TcpListener::bind("127.0.0.1:0").await.expect("closed port");
        let closed_address = closed.local_addr().expect("closed address");
        drop(closed);
        let unreachable =
            GitHubClient::new(format!("http://{closed_address}"), "test-token".to_owned())
                .expect("client");
        let unavailable = unreachable
            .get_pull_request("o", "r", 1)
            .await
            .expect_err("a refused connection is not a completed read");
        assert!(unavailable.is_transient(), "{unavailable}");
        server.abort();
    }

    #[tokio::test]
    async fn response_decoding_errors_are_not_transient_http_failures() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let base = format!("http://{address}");
        let router = Router::new().route("/malformed", get(malformed_pull));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("stub server");
        });

        let response = reqwest::Client::new()
            .get(format!("{base}/malformed"))
            .send()
            .await
            .expect("response");
        let error = response
            .json::<Value>()
            .await
            .expect_err("the body is not JSON");
        assert!(error.is_decode(), "{error}");
        assert!(!request_error(error).is_transient());
        server.abort();
    }
}
