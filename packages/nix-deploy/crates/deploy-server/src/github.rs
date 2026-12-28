//! GitHub REST client and App token provider for Deployments and Check Runs.

use std::future::Future;
use std::time::Duration;

use reqwest::{Client, Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::format::{
    CheckOutput, deserialize_opt_u64, non_empty, read_bounded_http_body, safe_http_url,
    truncate_description,
};

const TRANSIENT_HTTP_STATUSES: [u16; 4] = [500, 502, 503, 504];
const TOKEN_CMD_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4_096;
const MAX_STDERR_BYTES: usize = 512;
const MAX_RETRY_AFTER_SECS: u64 = 10;

/// Errors returned by GitHub API and token operations.
#[derive(Debug, Error)]
pub enum GitHubError {
    #[error("GitHub API HTTP {status}: {message}")]
    Api { status: u16, message: String },
    #[error("GitHub HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("failed to obtain GitHub App token: {0}")]
    Token(String),
    #[error("invalid GitHub API response: {0}")]
    InvalidResponse(String),
}

impl GitHubError {
    /// Return whether this error represents an HTTP error with the given status code.
    #[must_use]
    pub const fn is_status(&self, code: u16) -> bool {
        matches!(self, Self::Api { status, .. } if *status == code)
    }
}

/// Source of GitHub App installation tokens.
pub trait TokenSource: Send + Sync {
    fn get_token(
        &self,
        force_refresh: bool,
    ) -> impl Future<Output = Result<String, GitHubError>> + Send;
}

/// Invokes `github-app-token` to mint and refresh installation tokens.
#[derive(Debug, Clone)]
pub struct TokenProvider {
    pub github_app_dir: String,
    pub app_id: Option<String>,
    pub installation_id: Option<String>,
    pub private_key: Option<String>,
}

impl TokenSource for TokenProvider {
    async fn get_token(&self, force_refresh: bool) -> Result<String, GitHubError> {
        let mut cmd = Command::new("github-app-token");
        cmd.args(["token", "--config-dir", &self.github_app_dir]);
        if force_refresh {
            cmd.arg("--force-refresh");
        }
        for (flag, val) in [
            ("--app-id", self.app_id.as_deref()),
            ("--installation-id", self.installation_id.as_deref()),
            ("--private-key", self.private_key.as_deref()),
        ] {
            if let Some(v) = non_empty(val) {
                cmd.args([flag, v]);
            }
        }
        cmd.kill_on_drop(true);
        let output = tokio::time::timeout(TOKEN_CMD_TIMEOUT, cmd.output())
            .await
            .map_err(|_| {
                GitHubError::Token(format!(
                    "github-app-token timed out after {TOKEN_CMD_TIMEOUT:?}"
                ))
            })?
            .map_err(|err| GitHubError::Token(format!("failed to run github-app-token: {err}")))?;
        if !output.status.success() {
            let stderr_bytes = &output.stderr[..output.stderr.len().min(MAX_STDERR_BYTES)];
            let stderr = String::from_utf8_lossy(stderr_bytes)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            return Err(GitHubError::Token(format!(
                "github-app-token exited with {}: {stderr}",
                output.status
            )));
        }
        let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if token.is_empty() {
            return Err(GitHubError::Token(
                "github-app-token returned an empty token".to_owned(),
            ));
        }
        Ok(token)
    }
}

/// Request payload for creating a GitHub deployment.
#[derive(Debug, Clone)]
pub struct CreateDeployment<'a> {
    pub ref_name: &'a str,
    pub environment: &'a str,
    pub description: &'a str,
}

/// Request payload for creating a GitHub deployment status.
#[derive(Debug, Clone)]
pub struct CreateDeploymentStatus<'a> {
    pub state: &'a str,
    pub description: &'a str,
    pub log_url: Option<&'a str>,
    pub environment_url: Option<&'a str>,
}

/// Request payload for creating a GitHub Check Run.
#[derive(Debug, Clone)]
pub struct CreateCheckRun<'a> {
    pub name: &'a str,
    pub head_sha: &'a str,
    pub status: &'a str,
    pub conclusion: Option<&'a str>,
    pub details_url: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub started_at: Option<&'a str>,
    pub completed_at: Option<&'a str>,
    pub output: Option<CheckOutput>,
}

/// Request payload for updating a GitHub Check Run.
#[derive(Debug, Clone)]
pub struct UpdateCheckRun<'a> {
    pub status: Option<&'a str>,
    pub conclusion: Option<&'a str>,
    pub details_url: Option<&'a str>,
    pub completed_at: Option<&'a str>,
    pub output: Option<CheckOutput>,
}

/// Abstract GitHub Deployments and Check Runs API for testability.
pub trait GitHubApi: Send + Sync + 'static {
    fn create_deployment(
        &self,
        repo: &str,
        req: CreateDeployment<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> + Send;

    fn get_latest_deployment_status(
        &self,
        repo: &str,
        deployment_id: u64,
    ) -> impl Future<Output = Result<(Option<String>, Option<String>), GitHubError>> + Send;

    fn create_deployment_status(
        &self,
        repo: &str,
        deployment_id: u64,
        req: CreateDeploymentStatus<'_>,
    ) -> impl Future<Output = Result<Value, GitHubError>> + Send;

    fn create_check_run(
        &self,
        repo: &str,
        req: CreateCheckRun<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> + Send;

    fn update_check_run(
        &self,
        repo: &str,
        check_run_id: u64,
        req: UpdateCheckRun<'_>,
    ) -> impl Future<Output = Result<Value, GitHubError>> + Send;
}

/// Minimal `reqwest`-based GitHub REST client for Deployments and Check Runs.
#[derive(Debug)]
pub struct GitHubClient<T: TokenSource> {
    http: Client,
    api_base: String,
    token_source: T,
    cached_token: Mutex<Option<String>>,
    backoff: [Duration; 2],
}

impl<T: TokenSource> GitHubClient<T> {
    /// Construct a new GitHub client with a 30s request timeout and `(1s, 2s)` backoff.
    ///
    /// # Errors
    /// Returns [`GitHubError::Http`] if the underlying HTTP client fails to build.
    pub fn new(token_source: T, api_base: &str) -> Result<Self, GitHubError> {
        let http = Client::builder().timeout(Duration::from_secs(30)).build()?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_owned(),
            token_source,
            cached_token: Mutex::new(None),
            backoff: [Duration::from_secs(1), Duration::from_secs(2)],
        })
    }

    /// Override retry backoff delays (useful in tests).
    #[must_use]
    pub const fn with_backoff(mut self, backoff: [Duration; 2]) -> Self {
        self.backoff = backoff;
        self
    }

    async fn get_token(&self) -> Result<String, GitHubError> {
        let mut guard = self.cached_token.lock().await;
        if let Some(token) = guard.as_ref() {
            return Ok(token.clone());
        }
        let token = self.token_source.get_token(false).await?;
        *guard = Some(token.clone());
        drop(guard);
        Ok(token)
    }

    async fn refresh_if_stale(&self, failed_token: &str) -> Result<String, GitHubError> {
        let mut guard = self.cached_token.lock().await;
        if let Some(current) = guard.as_deref()
            && current != failed_token
        {
            return Ok(current.to_owned());
        }
        let token = self.token_source.get_token(true).await?;
        *guard = Some(token.clone());
        drop(guard);
        Ok(token)
    }

    async fn read_error_body(mut resp: reqwest::Response) -> String {
        let mut buf = Vec::with_capacity(MAX_ERROR_BODY_BYTES.min(512));
        while buf.len() < MAX_ERROR_BODY_BYTES {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let rem = MAX_ERROR_BODY_BYTES - buf.len();
                    buf.extend_from_slice(&chunk[..chunk.len().min(rem)]);
                }
                Ok(None) | Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).trim().to_owned()
    }

    fn retry_after_delay(
        headers: &reqwest::header::HeaderMap,
        fallback: Duration,
    ) -> Option<Duration> {
        if let Some(raw) = headers
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
        {
            if let Ok(secs) = raw.parse::<u64>() {
                return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
            }
            if let Ok(ts) = jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(raw) {
                let delta = ts.duration_since(jiff::Timestamp::now());
                let secs = delta.as_secs().max(0).cast_unsigned();
                return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
            }
            return Some(fallback);
        }
        if let Some(reset_secs) = headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
        {
            let now = jiff::Timestamp::now().as_second();
            let secs = reset_secs.saturating_sub(now).max(0).cast_unsigned();
            return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
        }
        None
    }

    fn is_secondary_rate_limit(headers: &reqwest::header::HeaderMap, detail: &str) -> bool {
        if headers.contains_key(reqwest::header::RETRY_AFTER) {
            return true;
        }
        if headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "0")
        {
            return true;
        }
        let lower = detail.to_ascii_lowercase();
        lower.contains("secondary rate limit")
            || lower.contains("rate limit exceeded")
            || lower.contains("abuse detection")
    }

    async fn request_bytes<B: Serialize + Sync>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<Vec<u8>, GitHubError> {
        let payload = body.map(serde_json::to_vec).transpose().map_err(|err| {
            GitHubError::InvalidResponse(format!("serialize request body: {err}"))
        })?;
        let is_idempotent = matches!(
            method,
            Method::GET | Method::HEAD | Method::PUT | Method::PATCH | Method::DELETE
        );
        let url = format!("{}{path}", self.api_base);
        let mut token = self.get_token().await?;
        let mut refreshed = false;
        let mut attempt = 0;

        loop {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Accept", "application/vnd.github+json")
                .header("Authorization", format!("Bearer {token}"))
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("User-Agent", "nix-deploy");
            if let Some(bytes) = &payload {
                req = req
                    .header("Content-Type", "application/json")
                    .body(bytes.clone());
            }

            let delay = match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        return read_bounded_http_body(resp, MAX_RESPONSE_BODY_BYTES)
                            .await
                            .map_err(|err| match err {
                                crate::format::ReadBodyError::Http(http_err) => {
                                    GitHubError::Http(http_err)
                                }
                                crate::format::ReadBodyError::TooLarge { max_bytes } => {
                                    GitHubError::InvalidResponse(format!(
                                        "GitHub API response exceeded {max_bytes} byte limit"
                                    ))
                                }
                            });
                    }
                    if status == StatusCode::UNAUTHORIZED && !refreshed {
                        refreshed = true;
                        token = self.refresh_if_stale(&token).await?;
                        continue;
                    }
                    let fallback_delay = self
                        .backoff
                        .get(attempt)
                        .copied()
                        .unwrap_or(self.backoff[self.backoff.len() - 1]);
                    let retry_after_hdr = Self::retry_after_delay(resp.headers(), fallback_delay);
                    let has_rate_limit_hdr =
                        resp.headers().contains_key(reqwest::header::RETRY_AFTER)
                            || resp
                                .headers()
                                .get("x-ratelimit-remaining")
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|v| v.trim() == "0");
                    let code = status.as_u16();
                    let headers_snapshot = resp.headers().clone();
                    let detail = Self::read_error_body(resp).await;
                    let is_rate_limited = status == StatusCode::TOO_MANY_REQUESTS
                        || (status == StatusCode::FORBIDDEN
                            && (has_rate_limit_hdr
                                || Self::is_secondary_rate_limit(&headers_snapshot, &detail)));
                    if is_rate_limited && attempt < self.backoff.len() {
                        retry_after_hdr.unwrap_or(self.backoff[attempt])
                    } else if is_idempotent
                        && TRANSIENT_HTTP_STATUSES.contains(&code)
                        && attempt < self.backoff.len()
                    {
                        self.backoff[attempt]
                    } else {
                        return Err(GitHubError::Api {
                            status: code,
                            message: detail,
                        });
                    }
                }
                Err(http_err) => {
                    if !is_idempotent || attempt >= self.backoff.len() {
                        return Err(GitHubError::Http(http_err));
                    }
                    self.backoff[attempt]
                }
            };
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }

    async fn request_typed<B: Serialize + Sync, R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<R, GitHubError> {
        let raw = self.request_bytes(method, path, body).await?;
        if raw.is_empty() {
            return Err(GitHubError::InvalidResponse(
                "empty response body".to_owned(),
            ));
        }
        serde_json::from_slice(&raw)
            .map_err(|err| GitHubError::InvalidResponse(format!("decode response JSON: {err}")))
    }

    async fn request_object<B: Serialize + Sync>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<Value, GitHubError> {
        let raw = self.request_bytes(method, path, Some(body)).await?;
        if raw.is_empty() {
            return Ok(Value::Object(serde_json::Map::new()));
        }
        let res: Value = serde_json::from_slice(&raw)
            .map_err(|err| GitHubError::InvalidResponse(format!("decode response JSON: {err}")))?;
        Ok(match res {
            Value::Object(_) => res,
            _ => Value::Object(serde_json::Map::new()),
        })
    }
}

#[derive(Default, Deserialize)]
struct IdResponse {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    id: Option<u64>,
}

#[derive(Deserialize)]
struct DeploymentStatusItem {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    id: Option<u64>,
    state: Option<String>,
    description: Option<String>,
}

#[derive(Serialize)]
struct DeploymentPayload<'a> {
    #[serde(rename = "ref")]
    ref_name: &'a str,
    environment: &'a str,
    auto_merge: bool,
    required_contexts: [&'a str; 0],
    description: String,
}

#[derive(Serialize)]
struct DeploymentStatusPayload<'a> {
    state: &'a str,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    log_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_url: Option<&'a str>,
}

#[derive(Serialize)]
struct CreateCheckRunPayload<'a> {
    name: &'a str,
    head_sha: &'a str,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    external_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<CheckOutput>,
}

#[derive(Serialize)]
struct UpdateCheckRunPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<CheckOutput>,
}

impl<T: TokenSource + 'static> GitHubApi for GitHubClient<T> {
    async fn create_deployment(
        &self,
        repo: &str,
        req: CreateDeployment<'_>,
    ) -> Result<u64, GitHubError> {
        let payload = DeploymentPayload {
            ref_name: req.ref_name,
            environment: req.environment,
            auto_merge: false,
            required_contexts: [],
            description: truncate_description(req.description, 140),
        };
        let res: IdResponse = self
            .request_typed(
                Method::POST,
                &format!("/repos/{repo}/deployments"),
                Some(&payload),
            )
            .await?;
        res.id.ok_or_else(|| {
            GitHubError::InvalidResponse("create_deployment returned invalid id".to_owned())
        })
    }

    async fn get_latest_deployment_status(
        &self,
        repo: &str,
        deployment_id: u64,
    ) -> Result<(Option<String>, Option<String>), GitHubError> {
        let items: Vec<DeploymentStatusItem> = self
            .request_typed(
                Method::GET,
                &format!("/repos/{repo}/deployments/{deployment_id}/statuses?per_page=100"),
                None::<&Value>,
            )
            .await?;
        Ok(items
            .into_iter()
            .filter_map(|item| Some((item.id?, item)))
            .max_by_key(|(id, _)| *id)
            .map_or((None, None), |(_, latest)| {
                (latest.state, latest.description)
            }))
    }

    async fn create_deployment_status(
        &self,
        repo: &str,
        deployment_id: u64,
        req: CreateDeploymentStatus<'_>,
    ) -> Result<Value, GitHubError> {
        let log_url = safe_http_url(non_empty(req.log_url));
        let environment_url = safe_http_url(non_empty(req.environment_url));
        let payload = DeploymentStatusPayload {
            state: req.state,
            description: truncate_description(req.description, 140),
            log_url: log_url.as_deref(),
            environment_url: environment_url.as_deref(),
        };
        self.request_object(
            Method::POST,
            &format!("/repos/{repo}/deployments/{deployment_id}/statuses"),
            &payload,
        )
        .await
    }

    async fn create_check_run(
        &self,
        repo: &str,
        req: CreateCheckRun<'_>,
    ) -> Result<u64, GitHubError> {
        let details_url = safe_http_url(non_empty(req.details_url));
        let payload = CreateCheckRunPayload {
            name: req.name,
            head_sha: req.head_sha,
            status: req.status,
            conclusion: req.conclusion,
            details_url: details_url.as_deref(),
            external_id: req.external_id,
            started_at: non_empty(req.started_at),
            completed_at: non_empty(req.completed_at),
            output: req.output,
        };
        let res: IdResponse = self
            .request_typed(
                Method::POST,
                &format!("/repos/{repo}/check-runs"),
                Some(&payload),
            )
            .await?;
        res.id.ok_or_else(|| {
            GitHubError::InvalidResponse("create_check_run returned invalid id".to_owned())
        })
    }

    async fn update_check_run(
        &self,
        repo: &str,
        check_run_id: u64,
        req: UpdateCheckRun<'_>,
    ) -> Result<Value, GitHubError> {
        let details_url = safe_http_url(non_empty(req.details_url));
        let payload = UpdateCheckRunPayload {
            status: req.status,
            conclusion: req.conclusion,
            details_url: details_url.as_deref(),
            completed_at: non_empty(req.completed_at),
            output: req.output,
        };
        self.request_object(
            Method::PATCH,
            &format!("/repos/{repo}/check-runs/{check_run_id}"),
            &payload,
        )
        .await
    }
}
