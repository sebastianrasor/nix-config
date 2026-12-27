//! Minimal GitHub REST client using `ureq` with `ETag` (`If-None-Match`) support.

use std::collections::BTreeMap;
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use ureq::Agent;

pub const DEFAULT_API_BASE: &str = "https://api.github.com";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const GITHUB_API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = "hydra-auto-merge";

/// RFC 3986 unreserved characters (`A-Za-z0-9-._~`), matching Python `urllib.parse.quote(s, safe="")`.
const QUERY_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Same as [`QUERY_ENCODE_SET`] but preserves `/`, matching Python `urllib.parse.quote(s, safe="/")`.
const REF_PATH_ENCODE_SET: &AsciiSet = &QUERY_ENCODE_SET.remove(b'/');

/// Percent-encode a query parameter value.
#[must_use]
pub fn encode_query_value(value: &str) -> String {
    utf8_percent_encode(value, QUERY_ENCODE_SET).to_string()
}

/// Percent-encode git ref path segments while preserving `/`.
#[must_use]
pub fn encode_ref_path(value: &str) -> String {
    utf8_percent_encode(value, REF_PATH_ENCODE_SET).to_string()
}

/// Response returned by a GitHub API request.
#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub status: u16,
    pub body: Option<Value>,
    pub headers: BTreeMap<String, String>,
}

/// Error returned by GitHub API calls.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ApiError {
    #[error("GitHub API HTTP {status}: {message}")]
    Http { status: u16, message: String },

    #[error("{0}")]
    Transport(String),

    #[error("{context}: {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("unsupported HTTP method: {0}")]
    UnsupportedMethod(String),
}

impl ApiError {
    /// Returns the HTTP status code if this error originated from an HTTP error response.
    #[must_use]
    pub const fn http_status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::Transport(_) | Self::Json { .. } | Self::UnsupportedMethod(_) => None,
        }
    }
}

/// Abstraction over GitHub REST requests for testing without network access.
pub trait GitHubApi {
    /// Bearer token associated with this client.
    fn token(&self) -> &str;

    /// Issue an authenticated GitHub REST request against `path`.
    ///
    /// # Errors
    /// Returns [`ApiError`] on transport, HTTP (non-2xx and non-304), or JSON decode errors.
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
    ) -> Result<ApiResponse, ApiError>;
}

/// Real GitHub REST client backed by `ureq`.
#[derive(Debug, Clone)]
pub struct GitHubClient {
    agent: Agent,
    token: String,
    api_base: String,
}

impl GitHubClient {
    /// Construct a new GitHub client pointing at `api_base`.
    #[must_use]
    pub fn new(token: impl Into<String>, api_base: impl Into<String>) -> Self {
        let agent = Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        let raw_base = api_base.into();
        let trimmed = raw_base.trim_end_matches('/').to_owned();
        Self {
            agent,
            token: token.into(),
            api_base: trimmed,
        }
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
    ) -> Result<ureq::http::Response<ureq::Body>, ApiError> {
        if !matches!(method, "GET" | "PATCH") {
            return Err(ApiError::UnsupportedMethod(method.to_owned()));
        }
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            .header("Accept", "application/vnd.github+json")
            .header("Authorization", format!("Bearer {}", self.token))
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .header("User-Agent", USER_AGENT);
        if let Some(etag) = if_none_match.filter(|s| !s.is_empty()) {
            builder = builder.header("If-None-Match", etag);
        }
        if let Some(payload) = body {
            let encoded = serde_json::to_vec(payload).map_err(|source| ApiError::Json {
                context: format!("failed to serialize {method} {url} body"),
                source,
            })?;
            run_request(
                &self.agent,
                builder.header("Content-Type", "application/json"),
                encoded,
            )
        } else {
            run_request(&self.agent, builder, ())
        }
    }
}

fn run_request(
    agent: &Agent,
    builder: ureq::http::request::Builder,
    body: impl ureq::AsSendBody,
) -> Result<ureq::http::Response<ureq::Body>, ApiError> {
    let req = builder
        .body(body)
        .map_err(|e| ApiError::Transport(e.to_string()))?;
    agent
        .run(req)
        .map_err(|e| ApiError::Transport(e.to_string()))
}

impl GitHubApi for GitHubClient {
    fn token(&self) -> &str {
        &self.token
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_none_match: Option<&str>,
    ) -> Result<ApiResponse, ApiError> {
        let url = format!("{}{path}", self.api_base);
        let mut resp = self.send(method, &url, body, if_none_match)?;
        let status = resp.status().as_u16();
        let headers: BTreeMap<String, String> = resp
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();

        if status == 304 {
            return Ok(ApiResponse {
                status,
                body: None,
                headers,
            });
        }

        let bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| ApiError::Transport(e.to_string()))?;

        if !resp.status().is_success() {
            let message = String::from_utf8_lossy(&bytes).trim().to_owned();
            return Err(ApiError::Http { status, message });
        }

        let parsed = if bytes.is_empty() {
            None
        } else {
            Some(
                serde_json::from_slice(&bytes).map_err(|source| ApiError::Json {
                    context: format!("failed to parse JSON from {method} {path}"),
                    source,
                })?,
            )
        };

        Ok(ApiResponse {
            status,
            body: parsed,
            headers,
        })
    }
}
