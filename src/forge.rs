use std::env;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{Error, Result};

const DEFAULT_API_URL: &str = "https://api.github.com";
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 10;
const ERROR_BODY_LIMIT: usize = 800;

/// Native GitHub facts observed for one pull request head.
#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub state: String,
    #[serde(default)]
    pub merged: bool,
    pub head: PullRef,
    pub base: PullRef,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullRef {
    #[serde(rename = "ref")]
    pub reference: String,
    pub sha: String,
    #[serde(default)]
    pub repo: Option<PullRepo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullRepo {
    pub name: String,
    pub owner: PullOwner,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullOwner {
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NativeReview {
    pub id: i64,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    pub user: NativeActor,
    #[serde(default)]
    pub commit_id: Option<String>,
    #[serde(default)]
    pub submitted_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NativeActor {
    pub id: u64,
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NativeReviewComment {
    pub id: i64,
    pub body: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub commit_id: Option<String>,
    #[serde(default)]
    pub pull_request_review_id: Option<i64>,
    #[serde(default)]
    pub user: Option<NativeActor>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NativeCheckRun {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub head_sha: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone)]
pub enum MergeOutcome {
    Merged,
    Rejected { status: u16, message: String },
}

pub struct ForgeClient {
    api_url: String,
    token: String,
    owner: String,
    name: String,
    agent: ureq::Agent,
}

impl ForgeClient {
    pub fn from_environment(owner: &str, name: &str) -> Result<Self> {
        let token = env::var("USINE_GITHUB_TOKEN")
            .or_else(|_| env::var("GITHUB_TOKEN"))
            .or_else(|_| env::var("GH_TOKEN"))
            .map_err(|_| {
                Error::Validation(
                    "no delivery credential is available; set USINE_GITHUB_TOKEN for native review observation"
                        .to_owned(),
                )
            })?;
        if token.trim().is_empty() {
            return Err(Error::Validation(
                "the delivery credential is empty; set USINE_GITHUB_TOKEN for native review observation"
                    .to_owned(),
            ));
        }
        let api_url = env::var("USINE_GITHUB_API_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_URL.to_owned());
        Self::new(api_url.trim_end_matches('/').to_owned(), token, owner, name)
    }

    pub fn new(api_url: String, token: String, owner: &str, name: &str) -> Result<Self> {
        if owner.trim().is_empty() || name.trim().is_empty() {
            return Err(Error::Validation(
                "GitHub delivery requires the repository owner and name".to_owned(),
            ));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        Ok(Self {
            api_url,
            token,
            owner: owner.to_owned(),
            name: name.to_owned(),
            agent,
        })
    }

    pub fn pull_request(&self, number: u64) -> Result<PullRequest> {
        let body = self.get(&self.repo(&format!("/pulls/{number}")))?;
        Ok(serde_json::from_str(&body)?)
    }

    pub fn open_pull_request(&self, branch: &str) -> Result<Option<PullRequest>> {
        let head = format!("{}:{branch}", self.owner);
        let path = self.repo(&format!(
            "/pulls?state=open&head={}&per_page={PAGE_SIZE}",
            encode(&head)
        ));
        let body = self.get(&path)?;
        let pulls: Vec<PullRequest> = serde_json::from_str(&body)?;
        let mut matching = pulls
            .into_iter()
            .filter(|pull| {
                pull.head.reference == branch
                    && pull
                        .head
                        .repo
                        .as_ref()
                        .is_none_or(|repo| repo.owner.login.eq_ignore_ascii_case(&self.owner))
            })
            .collect::<Vec<_>>();
        matching.sort_by_key(|pull| pull.number);
        Ok(matching.into_iter().next())
    }

    pub fn create_pull_request(
        &self,
        title: &str,
        branch: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest> {
        let payload = json!({
            "title": title,
            "head": branch,
            "base": base,
            "body": body,
        });
        let response = self.request("POST", &self.repo("/pulls"), Some(&payload))?;
        if !(200..300).contains(&response.status) {
            return Err(Error::Forge(format!(
                "could not create a pull request: HTTP {}: {}",
                response.status,
                bounded(&response.body)
            )));
        }
        Ok(serde_json::from_str(&response.body)?)
    }

    pub fn reviews(&self, number: u64) -> Result<Vec<NativeReview>> {
        self.paged(&self.repo(&format!("/pulls/{number}/reviews")))
    }

    pub fn review_comments(&self, number: u64, review_id: i64) -> Result<Vec<NativeReviewComment>> {
        self.paged(&self.repo(&format!("/pulls/{number}/reviews/{review_id}/comments")))
    }

    pub fn check_runs(&self, sha: &str) -> Result<Vec<NativeCheckRun>> {
        let path = self.repo(&format!("/commits/{}/check-runs", encode(sha)));
        let pages = self.pages(&path)?;
        let mut runs = Vec::new();
        for (index, body) in pages.into_iter().enumerate() {
            let value: Value = serde_json::from_str(&body).map_err(|error| {
                Error::Forge(format!("invalid check-run page {}: {error}", index + 1))
            })?;
            let entries = value
                .get("check_runs")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let page: Vec<NativeCheckRun> = serde_json::from_value(entries)?;
            runs.extend(page);
        }
        Ok(runs)
    }

    pub fn merge(&self, number: u64, sha: &str) -> Result<MergeOutcome> {
        let payload = json!({ "sha": sha });
        let response = self.request(
            "PUT",
            &self.repo(&format!("/pulls/{number}/merge")),
            Some(&payload),
        )?;
        if !(200..300).contains(&response.status) {
            return Ok(MergeOutcome::Rejected {
                status: response.status,
                message: bounded(&response.body),
            });
        }
        let value: Value = serde_json::from_str(&response.body)?;
        if value.get("merged").and_then(Value::as_bool) == Some(true) {
            Ok(MergeOutcome::Merged)
        } else {
            Ok(MergeOutcome::Rejected {
                status: response.status,
                message: bounded(&response.body),
            })
        }
    }

    fn repo(&self, suffix: &str) -> String {
        format!(
            "/repos/{}/{}{suffix}",
            encode(&self.owner),
            encode(&self.name)
        )
    }

    fn paged<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        for (index, body) in self.pages(path)?.into_iter().enumerate() {
            let page: Vec<T> = serde_json::from_str(&body).map_err(|error| {
                Error::Forge(format!("invalid GitHub page {}: {error}", index + 1))
            })?;
            items.extend(page);
        }
        Ok(items)
    }

    fn pages(&self, path: &str) -> Result<Vec<String>> {
        let mut pages = Vec::new();
        for page in 1..=MAX_PAGES {
            let separator = if path.contains('?') { '&' } else { '?' };
            let body = self.get(&format!(
                "{path}{separator}per_page={PAGE_SIZE}&page={page}"
            ))?;
            let length = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|value| value.as_array().map(Vec::len))
                .or_else(|| {
                    serde_json::from_str::<Value>(&body).ok().and_then(|value| {
                        value
                            .get("check_runs")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                    })
                })
                .unwrap_or(0);
            pages.push(body);
            if length < PAGE_SIZE {
                break;
            }
        }
        Ok(pages)
    }

    fn get(&self, path: &str) -> Result<String> {
        let response = self.request("GET", path, None)?;
        if !(200..300).contains(&response.status) {
            return Err(Error::Forge(format!(
                "GitHub request failed: HTTP {}: {}",
                response.status,
                bounded(&response.body)
            )));
        }
        Ok(response.body)
    }

    fn request(&self, method: &str, path: &str, payload: Option<&Value>) -> Result<HttpResponse> {
        let url = format!("{}{}", self.api_url, path);
        let response = if method == "GET" {
            self.agent
                .get(&url)
                .header("Authorization", &format!("Bearer {}", self.token))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("User-Agent", "usine")
                .call()
        } else {
            let payload = payload.ok_or_else(|| {
                Error::Forge(format!("GitHub {method} request requires a JSON body"))
            })?;
            let request = if method == "POST" {
                self.agent.post(&url)
            } else if method == "PUT" {
                self.agent.put(&url)
            } else {
                return Err(Error::Forge(format!(
                    "unsupported GitHub request method '{method}'"
                )));
            };
            request
                .header("Authorization", &format!("Bearer {}", self.token))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("User-Agent", "usine")
                .send_json(payload)
        }
        .map_err(|error| Error::Forge(format!("GitHub request could not be completed: {error}")))?;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| Error::Forge(format!("could not read GitHub response: {error}")))?;
        Ok(HttpResponse { status, body })
    }
}

struct HttpResponse {
    status: u16,
    body: String,
}

fn encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn bounded(value: &str) -> String {
    let mut text = value.trim().to_owned();
    if text.len() > ERROR_BODY_LIMIT {
        let mut cut = ERROR_BODY_LIMIT;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(" [truncated]");
    }
    text
}
