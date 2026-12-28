//! Typed GitHub REST client using `ureq` with `ETag` (`If-None-Match`) support.

use std::fmt;
use std::io::Read;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
/// Upper bound on paginated `/pulls` and `/commits/{sha}/status` pages fetched.
const MAX_PULLS_PAGES: usize = 100;
const MAX_STATUS_PAGES: usize = 100;
/// Cap HTTP error bodies included in logs and errors.
const MAX_ERROR_BODY_BYTES: u64 = 1024;
/// Default backoff hint when GitHub signals rate limiting without `Retry-After`/`X-RateLimit-Reset`.
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);
/// Upper bound on computed rate-limit sleep durations.
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Returned when GitHub signals primary or secondary rate limiting (HTTP 429 or 403).
#[derive(Debug, Clone)]
pub struct RateLimited {
    pub retry_after: Duration,
    pub message: String,
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RateLimited {}

/// Error returned when parsing a GitHub `owner/name` repository identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseRepoError;

impl fmt::Display for ParseRepoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("repository must be in 'owner/name' format using ASCII [A-Za-z0-9._-]")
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
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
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
pub enum StatusesPage {
    NotModified,
    Modified {
        statuses: Vec<CommitStatus>,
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

    /// List open pull requests targeting `base`, following pagination and optionally honoring `If-None-Match`.
    ///
    /// # Errors
    /// Returns an error on transport, unexpected HTTP status, JSON decode failure,
    /// or if pagination exceeds the page safety limit.
    pub fn list_open_pulls(
        &self,
        token: &SecretString,
        base: &str,
        if_none_match: Option<&str>,
    ) -> Result<PullsPage> {
        let url = self.endpoint(["pulls"])?;
        let mut all = Vec::new();
        let mut single_page_etag = None;

        for page in 1..=MAX_PULLS_PAGES {
            let mut req = auth_headers(self.agent.get(url.as_str()), token).query_pairs([
                ("state", "open"),
                ("base", base),
                ("per_page", MAX_PER_PAGE),
            ]);
            let page_str;
            if page == 1 {
                if let Some(etag) = if_none_match.filter(|s| !s.is_empty()) {
                    req = req.header("If-None-Match", etag);
                }
            } else {
                page_str = page.to_string();
                req = req.query("page", &page_str);
            }
            let mut resp = req
                .call()
                .with_context(|| format!("GET {} failed", url.path()))?;
            match resp.status() {
                StatusCode::NOT_MODIFIED if page == 1 => return Ok(PullsPage::NotModified),
                StatusCode::OK => {
                    let has_next = header_has_next_link(&resp);
                    if page == 1 && !has_next {
                        single_page_etag = response_etag(&resp);
                    }
                    let pulls: Vec<PullSummary> = resp
                        .body_mut()
                        .read_json()
                        .with_context(|| format!("failed to parse JSON from GET {}", url.path()))?;
                    let page_len = pulls.len();
                    all.extend(pulls);
                    if page_len == 0 || !has_next {
                        return Ok(PullsPage::Modified {
                            pulls: all,
                            // Only cache page-1 ETag when it covers the entire open-PR list.
                            etag: (page == 1).then_some(single_page_etag).flatten(),
                        });
                    }
                }
                _ => return Err(status_err(&mut resp, "GET", &url)),
            }
        }
        bail!(
            "GET {} exceeded maximum pagination limit ({MAX_PULLS_PAGES} pages)",
            url.path()
        );
    }

    /// Fetch all combined commit statuses for `sha`, following pagination.
    ///
    /// # Errors
    /// Returns an error on transport, non-2xx HTTP status, JSON decode failure,
    /// or if pagination exceeds the page safety limit.
    pub fn commit_statuses(&self, token: &SecretString, sha: &str) -> Result<Vec<CommitStatus>> {
        match self.commit_statuses_cached(token, sha, None)? {
            StatusesPage::Modified { statuses, .. } => Ok(statuses),
            StatusesPage::NotModified => {
                bail!("unexpected 304 Not Modified without If-None-Match")
            }
        }
    }

    /// Fetch all combined commit statuses for `sha`, optionally honoring `If-None-Match`.
    ///
    /// # Errors
    /// Returns an error on transport, non-2xx HTTP status, JSON decode failure,
    /// or if pagination exceeds the page safety limit.
    pub fn commit_statuses_cached(
        &self,
        token: &SecretString,
        sha: &str,
        if_none_match: Option<&str>,
    ) -> Result<StatusesPage> {
        let url = self.endpoint(["commits", sha, "status"])?;
        let mut all = Vec::new();
        let mut single_page_etag = None;
        for page in 1..=MAX_STATUS_PAGES {
            let page_str = page.to_string();
            let mut req = auth_headers(self.agent.get(url.as_str()), token)
                .query_pairs([("per_page", MAX_PER_PAGE), ("page", page_str.as_str())]);
            if page == 1
                && let Some(etag) = if_none_match.filter(|s| !s.is_empty())
            {
                req = req.header("If-None-Match", etag);
            }
            let mut resp = req
                .call()
                .with_context(|| format!("GET {} failed", url.path()))?;
            if page == 1 && resp.status() == StatusCode::NOT_MODIFIED {
                return Ok(StatusesPage::NotModified);
            }
            if !resp.status().is_success() {
                return Err(status_err(&mut resp, "GET", &url));
            }
            let has_next = header_has_next_link(&resp);
            let page_etag = (page == 1).then(|| response_etag(&resp)).flatten();
            let payload: StatusPayload = resp
                .body_mut()
                .read_json()
                .with_context(|| format!("failed to parse JSON from GET {}", url.path()))?;
            let page_len = payload.statuses.len();
            all.extend(payload.statuses);

            let more_by_count = payload.total_count.is_some_and(|total| all.len() < total);
            if page == 1 && !has_next && !more_by_count {
                single_page_etag = page_etag;
            }
            if page_len == 0 || (!has_next && !more_by_count) {
                return Ok(StatusesPage::Modified {
                    statuses: all,
                    etag: (page == 1).then_some(single_page_etag).flatten(),
                });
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

fn response_etag(resp: &Response<ureq::Body>) -> Option<String> {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn header_has_next_link(resp: &Response<ureq::Body>) -> bool {
    resp.headers()
        .get("link")
        .and_then(|v| v.to_str().ok())
        .is_some_and(has_next_link)
}

fn split_respecting_quotes(input: &str, sep: char, track_angles: bool) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut in_angles = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' if !in_angles => in_quotes = !in_quotes,
            '<' if track_angles && !in_quotes => in_angles = true,
            '>' if track_angles && !in_quotes => in_angles = false,
            c if c == sep && !in_quotes && !in_angles => {
                parts.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn unquote_link_param(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
}

fn has_next_link(header: &str) -> bool {
    split_respecting_quotes(header, ',', true)
        .into_iter()
        .any(|entry| {
            let Some((_, params)) = entry.split_once('>') else {
                return false;
            };
            split_respecting_quotes(params, ';', false)
                .into_iter()
                .any(|param| {
                    let Some((key, val)) = param.trim().split_once('=') else {
                        return false;
                    };
                    key.trim().eq_ignore_ascii_case("rel")
                        && unquote_link_param(val)
                            .split_ascii_whitespace()
                            .any(|rel| rel.eq_ignore_ascii_case("next"))
                })
        })
}

fn read_body(resp: &mut Response<ureq::Body>) -> String {
    let mut buf = Vec::new();
    if let Err(err) = resp
        .body_mut()
        .as_reader()
        .take(MAX_ERROR_BODY_BYTES + 1)
        .read_to_end(&mut buf)
    {
        return format!("<failed to read body: {err}>");
    }
    let limit = usize::try_from(MAX_ERROR_BODY_BYTES).unwrap_or(1024);
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    if truncated {
        format!("{trimmed}... (truncated)")
    } else {
        trimmed.to_owned()
    }
}

fn parse_retry_after(resp: &Response<ureq::Body>, now: SystemTime) -> Option<Duration> {
    if let Some(secs) = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_secs(secs).min(MAX_BACKOFF));
    }
    let reset_epoch = resp
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())?;
    let now_epoch = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(reset_epoch.saturating_sub(now_epoch).max(1)).min(MAX_BACKOFF))
}

fn is_rate_limited(resp: &Response<ureq::Body>) -> bool {
    match resp.status() {
        StatusCode::TOO_MANY_REQUESTS => true,
        StatusCode::FORBIDDEN => {
            resp.headers().contains_key("retry-after")
                || resp
                    .headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.trim() == "0")
        }
        _ => false,
    }
}

fn status_err(resp: &mut Response<ureq::Body>, method: &str, url: &Url) -> Error {
    let status = resp.status().as_u16();
    let rate_limited = is_rate_limited(resp);
    let retry_after = rate_limited
        .then(|| parse_retry_after(resp, SystemTime::now()).unwrap_or(DEFAULT_RATE_LIMIT_BACKOFF));
    let message = format!(
        "GitHub API {method} {} returned HTTP {status}: {}",
        url.path(),
        read_body(resp)
    );
    if let Some(retry_after) = retry_after {
        return Error::new(RateLimited {
            retry_after,
            message,
        });
    }
    anyhow!(message)
}
