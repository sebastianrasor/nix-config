//! Typed GitHub REST client using `ureq` with `ETag` (`If-None-Match`) support.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::Agent;
use ureq::http::{Response, StatusCode};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use url::Url;

pub const DEFAULT_API_BASE: &str = "https://api.github.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const GITHUB_API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = "hydra-auto-merge";
/// GitHub REST API maximum `per_page` value for paginated endpoints.
const MAX_PER_PAGE: &str = "100";
/// Upper bound on `/commits/{sha}/status` pages fetched to guard against runaway pagination.
const MAX_STATUS_PAGES: usize = 100;

/// Error returned when parsing a GitHub `owner/name` repository identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseRepoError;

impl fmt::Display for ParseRepoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "repository must be in 'owner/name' format without whitespace or path traversal",
        )
    }
}

impl std::error::Error for ParseRepoError {}

/// Validated GitHub repository identifier in `owner/name` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    owner: String,
    name: String,
}

impl fmt::Display for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl FromStr for Repo {
    type Err = ParseRepoError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let valid = |seg: &str| {
            !seg.is_empty() && seg != "." && seg != ".." && !seg.chars().any(char::is_whitespace)
        };
        let (owner, name) = s.split_once('/').ok_or(ParseRepoError)?;
        if name.contains('/') || !valid(owner) || !valid(name) {
            return Err(ParseRepoError);
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct BranchRef {
    #[serde(rename = "ref")]
    pub(crate) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CommitRef {
    pub(crate) sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PullSummary {
    pub(crate) number: u64,
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) draft: bool,
    pub(crate) base: BranchRef,
    pub(crate) head: CommitRef,
}

impl PullSummary {
    #[must_use]
    pub fn is_open_on(&self, base: &str) -> bool {
        !self.draft && self.state == "open" && self.base.name == base
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct PullDetail {
    #[serde(flatten)]
    pub(crate) summary: PullSummary,
    pub(crate) commits: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CommitStatus {
    pub context: String,
    pub state: String,
}

#[derive(Deserialize)]
struct StatusPayload {
    #[serde(default)]
    statuses: Vec<CommitStatus>,
    total_count: Option<usize>,
}

#[derive(Deserialize)]
struct GitRefResponse {
    object: CommitRef,
}

#[derive(Serialize)]
struct FastForwardBody<'a> {
    sha: &'a str,
    force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullsPage {
    NotModified,
    Modified {
        pulls: Vec<PullSummary>,
        etag: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastForwardOutcome {
    Updated,
    Rejected(String),
}

/// Reusable GitHub REST client scoped to a single repository.
#[derive(Debug, Clone)]
pub struct GitHubClient {
    agent: Agent,
    repo_base: Url,
    repo: Repo,
}

impl GitHubClient {
    /// Construct a reusable client targeting `api_base` for `repo`.
    ///
    /// # Errors
    /// Returns an error if `api_base` is not an `http` or `https` URL capable of holding path segments.
    pub fn new(api_base: &Url, repo: Repo) -> Result<Self> {
        ensure!(
            matches!(api_base.scheme(), "http" | "https") && !api_base.cannot_be_a_base(),
            "GitHub API base URL must be an http(s) URL: {api_base}"
        );
        let mut repo_base = api_base.clone();
        repo_base
            .path_segments_mut()
            .map_err(|()| anyhow!("GitHub API base URL cannot be a base: {api_base}"))?
            .pop_if_empty()
            .extend(["repos", repo.owner.as_str(), repo.name.as_str()]);
        #[expect(deprecated, reason = "avoid aws-lc-sys native build in Nix")]
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        let agent = Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .user_agent(USER_AGENT)
            .tls_config(tls)
            .build()
            .new_agent();
        Ok(Self {
            agent,
            repo_base,
            repo,
        })
    }

    #[must_use]
    pub const fn repo(&self) -> &Repo {
        &self.repo
    }

    fn endpoint<'a>(&self, segments: impl IntoIterator<Item = &'a str>) -> Result<Url> {
        let mut url = self.repo_base.clone();
        url.path_segments_mut()
            .map_err(|()| anyhow!("repo base URL cannot be a base: {}", self.repo_base))?
            .extend(segments);
        Ok(url)
    }

    fn get_json<'a, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        segments: impl IntoIterator<Item = &'a str>,
    ) -> Result<T> {
        let url = self.endpoint(segments)?;
        let mut resp = auth_headers(self.agent.get(url.as_str()), token)
            .call()
            .with_context(|| format!("GET {} failed", url.path()))?;
        if !resp.status().is_success() {
            return Err(status_err(&mut resp, "GET", &url));
        }
        resp.body_mut()
            .read_json()
            .with_context(|| format!("failed to parse JSON from GET {}", url.path()))
    }

    /// List open pull requests targeting `base`, optionally honoring `If-None-Match`.
    ///
    /// # Errors
    /// Returns an error on transport, unexpected HTTP status, or JSON decode failure.
    pub fn list_open_pulls(
        &self,
        token: &SecretString,
        base: &str,
        if_none_match: Option<&str>,
    ) -> Result<PullsPage> {
        let url = self.endpoint(["pulls"])?;
        let mut req = auth_headers(self.agent.get(url.as_str()), token).query_pairs([
            ("state", "open"),
            ("base", base),
            ("per_page", MAX_PER_PAGE),
        ]);
        if let Some(etag) = if_none_match.filter(|s| !s.is_empty()) {
            req = req.header("If-None-Match", etag);
        }
        let mut resp = req
            .call()
            .with_context(|| format!("GET {} failed", url.path()))?;
        match resp.status() {
            StatusCode::NOT_MODIFIED => Ok(PullsPage::NotModified),
            StatusCode::OK => {
                let etag = resp
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let pulls = resp
                    .body_mut()
                    .read_json()
                    .with_context(|| format!("failed to parse JSON from GET {}", url.path()))?;
                Ok(PullsPage::Modified { pulls, etag })
            }
            _ => Err(status_err(&mut resp, "GET", &url)),
        }
    }

    /// Fetch all combined commit statuses for `sha`, following pagination.
    ///
    /// # Errors
    /// Returns an error on transport, non-2xx HTTP status, JSON decode failure,
    /// or if pagination exceeds the page safety limit.
    pub fn commit_statuses(&self, token: &SecretString, sha: &str) -> Result<Vec<CommitStatus>> {
        let url = self.endpoint(["commits", sha, "status"])?;
        let mut all = Vec::new();
        for page in 1..=MAX_STATUS_PAGES {
            let page_str = page.to_string();
            let mut resp = auth_headers(self.agent.get(url.as_str()), token)
                .query_pairs([("per_page", MAX_PER_PAGE), ("page", page_str.as_str())])
                .call()
                .with_context(|| format!("GET {} failed", url.path()))?;
            if !resp.status().is_success() {
                return Err(status_err(&mut resp, "GET", &url));
            }
            let has_next = resp
                .headers()
                .get("link")
                .and_then(|v| v.to_str().ok())
                .is_some_and(has_next_link);
            let payload: StatusPayload = resp
                .body_mut()
                .read_json()
                .with_context(|| format!("failed to parse JSON from GET {}", url.path()))?;
            let page_len = payload.statuses.len();
            all.extend(payload.statuses);

            let more_by_count = payload.total_count.is_some_and(|total| all.len() < total);
            if page_len == 0 || (!has_next && !more_by_count) {
                return Ok(all);
            }
        }
        bail!(
            "GET {} exceeded maximum pagination limit ({MAX_STATUS_PAGES} pages)",
            url.path()
        );
    }

    pub(crate) fn get_pull(&self, token: &SecretString, pr_num: u64) -> Result<PullDetail> {
        let pr_seg = pr_num.to_string();
        self.get_json(token, ["pulls", &pr_seg])
    }

    /// Resolve the current HEAD SHA of `branch`.
    ///
    /// # Errors
    /// Returns an error on transport, non-2xx HTTP status, JSON decode failure, or an empty SHA.
    pub fn get_head_sha(&self, token: &SecretString, branch: &str) -> Result<String> {
        let ref_resp: GitRefResponse = self.get_json(
            token,
            ["git", "ref", "heads"].into_iter().chain(branch.split('/')),
        )?;
        ensure!(
            !ref_resp.object.sha.is_empty(),
            "Could not resolve HEAD SHA for {branch}"
        );
        Ok(ref_resp.object.sha)
    }

    /// Attempt a non-forced fast-forward update of `branch` to `sha`.
    ///
    /// # Errors
    /// Returns an error on transport or HTTP statuses other than 2xx and 422.
    pub fn fast_forward_ref(
        &self,
        token: &SecretString,
        branch: &str,
        sha: &str,
    ) -> Result<FastForwardOutcome> {
        let url = self.endpoint(
            ["git", "refs", "heads"]
                .into_iter()
                .chain(branch.split('/')),
        )?;
        let mut resp = auth_headers(self.agent.patch(url.as_str()), token)
            .send_json(FastForwardBody { sha, force: false })
            .with_context(|| format!("PATCH {} failed", url.path()))?;
        if resp.status() == StatusCode::UNPROCESSABLE_ENTITY {
            return Ok(FastForwardOutcome::Rejected(format!(
                "GitHub API HTTP 422: {}",
                read_body(&mut resp)
            )));
        }
        if !resp.status().is_success() {
            return Err(status_err(&mut resp, "PATCH", &url));
        }
        Ok(FastForwardOutcome::Updated)
    }
}

fn auth_headers<B>(req: ureq::RequestBuilder<B>, token: &SecretString) -> ureq::RequestBuilder<B> {
    req.header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {}", token.expose_secret()))
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
}

fn has_next_link(header: &str) -> bool {
    header.split(',').any(|entry| {
        let Some((_, params)) = entry.split_once('>') else {
            return false;
        };
        params.split(';').any(|param| {
            let Some((key, val)) = param.trim().split_once('=') else {
                return false;
            };
            key.trim().eq_ignore_ascii_case("rel")
                && val
                    .trim()
                    .trim_matches('"')
                    .split_ascii_whitespace()
                    .any(|rel| rel.eq_ignore_ascii_case("next"))
        })
    })
}

fn read_body(resp: &mut Response<ureq::Body>) -> String {
    resp.body_mut().read_to_string().map_or_else(
        |err| format!("<failed to read body: {err}>"),
        |s| s.trim().to_owned(),
    )
}

fn status_err(resp: &mut Response<ureq::Body>, method: &str, url: &Url) -> Error {
    let status = resp.status().as_u16();
    anyhow!(
        "GitHub API {method} {} returned HTTP {status}: {}",
        url.path(),
        read_body(resp)
    )
}
