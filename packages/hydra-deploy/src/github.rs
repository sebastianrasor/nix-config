//! GitHub REST client and App token provider for Deployments and Check Runs.

use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use backon::{ExponentialBuilder, Retryable};
use bytes::Bytes;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::format::{non_empty, truncate_description};
use crate::models::{
    CheckOutput, CheckRunConclusion, CheckRunStatus, DeploymentState, deserialize_opt_u64,
};

const API_VERSION_HEADER: HeaderName = HeaderName::from_static("x-github-api-version");
const DEFAULT_RETRY_MIN_DELAY: Duration = Duration::from_secs(1);
const RETRY_MAX_TIMES: usize = 2;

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

    const fn is_transient(&self) -> bool {
        match self {
            Self::Http(_) => true,
            Self::Api { status, .. } => matches!(*status, 500 | 502 | 503 | 504),
            Self::Token(_) | Self::InvalidResponse(_) => false,
        }
    }
}

/// Source of GitHub App installation tokens.
pub trait TokenSource: Send + Sync {
    fn get_token(
        &self,
        force_refresh: bool,
    ) -> impl Future<Output = Result<SecretString, GitHubError>> + Send;
}

/// Invokes `github-app-token` to mint and refresh installation tokens.
#[derive(Debug, Clone)]
pub struct TokenProvider {
    pub github_app_dir: PathBuf,
    pub app_id: Option<String>,
    pub installation_id: Option<String>,
    pub private_key: Option<PathBuf>,
}

impl TokenSource for TokenProvider {
    async fn get_token(&self, force_refresh: bool) -> Result<SecretString, GitHubError> {
        let mut cmd = Command::new("github-app-token");
        cmd.arg("token")
            .arg("--config-dir")
            .arg(&self.github_app_dir)
            .stdin(Stdio::null());
        if force_refresh {
            cmd.arg("--force-refresh");
        }
        for (flag, val) in [
            ("--app-id", self.app_id.as_deref()),
            ("--installation-id", self.installation_id.as_deref()),
        ] {
            if let Some(v) = non_empty(val) {
                cmd.args([flag, v]);
            }
        }
        if let Some(key_path) = self
            .private_key
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            cmd.arg("--private-key").arg(key_path);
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
        Ok(SecretString::from(token))
    }
}

#[expect(
    clippy::ref_option_ref,
    reason = "serde skip_serializing_if always passes the field by reference"
)]
fn is_none_or_empty(value: &Option<&str>) -> bool {
    value.is_none_or(str::is_empty)
}

fn serialize_truncated_140<S: Serializer>(value: &&str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&truncate_description(value, 140))
}

/// Request payload for creating a GitHub deployment.
#[derive(Debug, Clone, Serialize)]
pub struct CreateDeployment<'a> {
    #[serde(rename = "ref")]
    pub ref_name: &'a str,
    pub environment: &'a str,
    #[serde(serialize_with = "serialize_truncated_140")]
    pub description: &'a str,
}

#[derive(Serialize)]
struct CreateDeploymentBody<'a> {
    #[serde(flatten)]
    req: &'a CreateDeployment<'a>,
    auto_merge: bool,
    required_contexts: &'static [&'static str],
}

/// Request payload for creating a GitHub deployment status.
#[derive(Debug, Clone, Serialize)]
pub struct CreateDeploymentStatus<'a> {
    pub state: DeploymentState,
    #[serde(serialize_with = "serialize_truncated_140")]
    pub description: &'a str,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub log_url: Option<&'a str>,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub environment_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_inactive: Option<bool>,
}

/// Request payload for creating a GitHub Check Run.
#[derive(Debug, Clone, Serialize)]
pub struct CreateCheckRun<'a> {
    pub name: &'a str,
    pub head_sha: &'a str,
    pub status: CheckRunStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<CheckRunConclusion>,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub details_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<&'a str>,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub started_at: Option<&'a str>,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub completed_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CheckOutput>,
}

/// Request payload for updating a GitHub Check Run.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckRun<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<CheckRunStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<CheckRunConclusion>,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub details_url: Option<&'a str>,
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub completed_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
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
    ) -> impl Future<Output = Result<(Option<DeploymentState>, Option<String>), GitHubError>> + Send;

    fn create_deployment_status(
        &self,
        repo: &str,
        deployment_id: u64,
        req: CreateDeploymentStatus<'_>,
    ) -> impl Future<Output = Result<(), GitHubError>> + Send;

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
    ) -> impl Future<Output = Result<(), GitHubError>> + Send;
}

#[derive(Debug)]
struct GitHubClientInner<T> {
    http: Client,
    api_base: String,
    token_source: T,
    cached_token: Mutex<Option<SecretString>>,
}

/// Minimal `reqwest`-based GitHub REST client for Deployments and Check Runs.
#[derive(Debug, Clone)]
pub struct GitHubClient<T> {
    inner: Arc<GitHubClientInner<T>>,
    retry_min_delay: Duration,
}

impl<T: TokenSource> GitHubClient<T> {
    /// Construct a new GitHub client with a 30s timeout and `(1s, 2s)` exponential retry backoff.
    ///
    /// # Errors
    /// Returns [`GitHubError::Http`] if the underlying HTTP client fails to build.
    pub fn new(token_source: T, api_base: impl AsRef<str>) -> Result<Self, GitHubError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(API_VERSION_HEADER, HeaderValue::from_static("2022-11-28"));
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("hydra-deploy")
            .default_headers(headers)
            .build()?;
        Ok(Self {
            inner: Arc::new(GitHubClientInner {
                http,
                api_base: api_base.as_ref().trim_end_matches('/').to_owned(),
                token_source,
                cached_token: Mutex::new(None),
            }),
            retry_min_delay: DEFAULT_RETRY_MIN_DELAY,
        })
    }

    /// Override the initial retry delay (useful in tests).
    #[must_use]
    pub const fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_min_delay = delay;
        self
    }

    async fn get_token(&self, force_refresh: bool) -> Result<SecretString, GitHubError> {
        let mut guard = self.inner.cached_token.lock().await;
        if !force_refresh && let Some(token) = guard.as_ref() {
            return Ok(token.clone());
        }
        let token = self.inner.token_source.get_token(force_refresh).await?;
        *guard = Some(token.clone());
        drop(guard);
        Ok(token)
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

    async fn send_with_backoff(
        &self,
        method: &Method,
        url: &str,
        payload: Option<&Vec<u8>>,
        token: &SecretString,
    ) -> Result<Bytes, GitHubError> {
        let attempt = || async {
            let mut req = self
                .inner
                .http
                .request(method.clone(), url)
                .bearer_auth(token.expose_secret());
            if let Some(bytes) = payload {
                req = req
                    .header(CONTENT_TYPE, "application/json")
                    .body(bytes.clone());
            }
            let resp = req.send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp.bytes().await?);
            }
            let code = status.as_u16();
            let message = resp.text().await.unwrap_or_default().trim().to_owned();
            Err(GitHubError::Api {
                status: code,
                message,
            })
        };
        let backoff = ExponentialBuilder::default()
            .with_min_delay(self.retry_min_delay)
            .with_factor(2.0)
            .with_max_times(RETRY_MAX_TIMES);
        attempt.retry(backoff).when(GitHubError::is_transient).await
    }

    async fn send_with_retry<B: Serialize + Sync>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<Bytes, GitHubError> {
        let payload = body.map(serde_json::to_vec).transpose().map_err(|err| {
            GitHubError::InvalidResponse(format!("serialize request body: {err}"))
        })?;
        let url = format!("{}{path}", self.inner.api_base);
        let token = self.get_token(false).await?;
        match self
            .send_with_backoff(&method, &url, payload.as_ref(), &token)
            .await
        {
            Err(err) if err.is_status(StatusCode::UNAUTHORIZED.as_u16()) => {
                let fresh = self.get_token(true).await?;
                self.send_with_backoff(&method, &url, payload.as_ref(), &fresh)
                    .await
            }
            other => other,
        }
    }

    async fn request_typed<B: Serialize + Sync, R: DeserializeOwned + Default>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<R, GitHubError> {
        let raw = self.send_with_retry(method, path, body).await?;
        if raw.is_empty() {
            return Ok(R::default());
        }
        serde_json::from_slice(&raw)
            .map_err(|err| GitHubError::InvalidResponse(format!("decode response JSON: {err}")))
    }

    async fn request_empty<B: Serialize + Sync>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<(), GitHubError> {
        self.send_with_retry(method, path, Some(body))
            .await
            .map(|_| ())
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
    state: Option<DeploymentState>,
    description: Option<String>,
}

impl<T: TokenSource> GitHubApi for GitHubClient<T> {
    async fn create_deployment(
        &self,
        repo: &str,
        req: CreateDeployment<'_>,
    ) -> Result<u64, GitHubError> {
        let body = CreateDeploymentBody {
            req: &req,
            auto_merge: false,
            required_contexts: &[],
        };
        let res: IdResponse = self
            .request_typed(
                Method::POST,
                &format!("/repos/{repo}/deployments"),
                Some(&body),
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
    ) -> Result<(Option<DeploymentState>, Option<String>), GitHubError> {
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
    ) -> Result<(), GitHubError> {
        self.request_empty(
            Method::POST,
            &format!("/repos/{repo}/deployments/{deployment_id}/statuses"),
            &req,
        )
        .await
    }

    async fn create_check_run(
        &self,
        repo: &str,
        req: CreateCheckRun<'_>,
    ) -> Result<u64, GitHubError> {
        let res: IdResponse = self
            .request_typed(
                Method::POST,
                &format!("/repos/{repo}/check-runs"),
                Some(&req),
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
    ) -> Result<(), GitHubError> {
        self.request_empty(
            Method::PATCH,
            &format!("/repos/{repo}/check-runs/{check_run_id}"),
            &req,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct StaticTokenSource;

    impl TokenSource for StaticTokenSource {
        fn get_token(
            &self,
            _force_refresh: bool,
        ) -> impl Future<Output = Result<SecretString, GitHubError>> + Send {
            std::future::ready(Ok(SecretString::from("ghs_super_secret_token_value")))
        }
    }

    #[tokio::test]
    async fn debug_redacts_cached_token() {
        #[expect(
            deprecated,
            reason = "intentionally using ring to match async-nats and avoid aws-lc-sys/CMake"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client =
            GitHubClient::new(StaticTokenSource, "https://api.github.com").expect("client");
        let _ = client.get_token(false).await.expect("token");
        let rendered = format!("{client:?}");
        assert!(rendered.contains("GitHubClient"));
        assert!(!rendered.contains("ghs_super_secret_token_value"));
    }
}
