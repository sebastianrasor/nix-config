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

use crate::format::{non_empty, truncate_description};
use crate::models::{CheckOutput, deserialize_opt_u64};

const TRANSIENT_HTTP_STATUSES: [u16; 4] = [500, 502, 503, 504];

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
        let output = cmd
            .output()
            .await
            .map_err(|err| GitHubError::Token(format!("failed to run github-app-token: {err}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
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
    pub auto_inactive: Option<bool>,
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
pub trait GitHubApi: Send + Sync {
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

    /// Override retry backoff durations (useful in tests).
    #[must_use]
    pub const fn with_backoff(mut self, backoff: [Duration; 2]) -> Self {
        self.backoff = backoff;
        self
    }

    async fn get_token(&self, force_refresh: bool) -> Result<String, GitHubError> {
        let mut guard = self.cached_token.lock().await;
        if !force_refresh && let Some(token) = guard.as_ref() {
            return Ok(token.clone());
        }
        let token = self.token_source.get_token(force_refresh).await?;
        *guard = Some(token.clone());
        drop(guard);
        Ok(token)
    }

    async fn clear_token(&self) {
        *self.cached_token.lock().await = None;
    }

    /// Send an authenticated GitHub REST request with 401 refresh and transient retries.
    ///
    /// # Errors
    /// Returns [`GitHubError`] on token errors, exhausted retries, or non-2xx API responses.
    pub async fn request<B: Serialize + Sync>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<Value, GitHubError> {
        self.request_typed(method, path, body).await
    }

    async fn request_typed<B: Serialize + Sync, R: DeserializeOwned + Default>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<R, GitHubError> {
        let payload = body.map(serde_json::to_vec).transpose().map_err(|err| {
            GitHubError::InvalidResponse(format!("serialize request body: {err}"))
        })?;
        let url = format!("{}{path}", self.api_base);
        let mut refreshed = false;
        let mut attempt = 0;

        loop {
            let token = self.get_token(false).await?;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Accept", "application/vnd.github+json")
                .header("Authorization", format!("Bearer {token}"))
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("User-Agent", "hydra-deploy");
            if let Some(bytes) = &payload {
                req = req
                    .header("Content-Type", "application/json")
                    .body(bytes.clone());
            }

            let err = match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let raw = resp.bytes().await?;
                        if raw.is_empty() {
                            return Ok(R::default());
                        }
                        return serde_json::from_slice(&raw).map_err(|err| {
                            GitHubError::InvalidResponse(format!("decode response JSON: {err}"))
                        });
                    }
                    if status == StatusCode::UNAUTHORIZED && !refreshed {
                        refreshed = true;
                        self.clear_token().await;
                        let _ = self.get_token(true).await?;
                        continue;
                    }
                    let code = status.as_u16();
                    let detail = resp.text().await.unwrap_or_default().trim().to_owned();
                    let api_err = GitHubError::Api {
                        status: code,
                        message: detail,
                    };
                    if !TRANSIENT_HTTP_STATUSES.contains(&code) {
                        return Err(api_err);
                    }
                    api_err
                }
                Err(http_err) => GitHubError::Http(http_err),
            };
            if attempt < self.backoff.len() {
                tokio::time::sleep(self.backoff[attempt]).await;
                attempt += 1;
                continue;
            }
            return Err(err);
        }
    }

    async fn request_object<B: Serialize + Sync>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<Value, GitHubError> {
        let res = self.request(method, path, Some(body)).await?;
        Ok(if res.is_object() {
            res
        } else {
            Value::Object(serde_json::Map::new())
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
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_inactive: Option<bool>,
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

impl<T: TokenSource> GitHubApi for GitHubClient<T> {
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
        let payload = DeploymentStatusPayload {
            state: req.state,
            description: truncate_description(req.description, 140),
            log_url: non_empty(req.log_url),
            environment_url: non_empty(req.environment_url),
            auto_inactive: req.auto_inactive,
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
        let payload = CreateCheckRunPayload {
            name: req.name,
            head_sha: req.head_sha,
            status: req.status,
            conclusion: req.conclusion,
            details_url: non_empty(req.details_url),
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
        let payload = UpdateCheckRunPayload {
            status: req.status,
            conclusion: req.conclusion,
            details_url: non_empty(req.details_url),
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
