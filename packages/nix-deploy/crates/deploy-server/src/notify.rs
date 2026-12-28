//! Hydra `RunCommand` notification handling and SSH commit signature verification.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;
use url::Url;

use crate::format::{
    ReadBodyError, build_runlog_url, deserialize_opt_u64, extract_flake_rev_for_repo,
    extract_host_builds, read_bounded_http_body,
};
use crate::github::GitHubApi;
use crate::orchestrator::{BatchContext, Orchestrator};

const HYDRA_FETCH_RETRIES: usize = 5;
const HYDRA_RETRY_DELAY: Duration = Duration::from_secs(2);
const GIT_FETCH_RETRIES: usize = 3;
const GIT_RETRY_DELAY: Duration = Duration::from_secs(2);
const GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_CMD_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum size in bytes of an inline `HYDRA_JSON` payload.
///
/// 128 KiB guarantees worst-case 6x JSON control-character escaping stays under `MAX_FRAME_BYTES` (1 MiB).
pub const MAX_HYDRA_JSON_BYTES: usize = 128 * 1024;
const MAX_HYDRA_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 512;

/// Errors emitted while processing a Hydra notification.
#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("failed to read Hydra JSON {path}: {source}")]
    ReadHydraJson {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Hydra JSON exceeds {max} byte limit")]
    HydraJsonTooLarge { max: usize },
    #[error("failed to parse Hydra JSON: {source}")]
    ParseHydraJson {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to fetch Hydra API {url}: {message}")]
    HydraFetch { url: String, message: String },
    #[error("failed to initialize HTTP client: {0}")]
    HttpClient(#[from] reqwest::Error),
    #[error("{0}")]
    Signature(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Configuration for [`run_notify`].
#[derive(Debug, Clone)]
pub struct NotifyConfig {
    pub hydra_api: String,
    pub hydra_url: String,
    pub repo: String,
    pub verify_signature: bool,
    pub allowed_signers: Option<PathBuf>,
    pub clone_url: Option<String>,
}

/// Abstract Hydra HTTP JSON fetcher for offline tests.
pub trait HydraFetcher: Send + Sync {
    fn fetch_json(&self, url: &str) -> impl Future<Output = Result<Value, NotifyError>> + Send;
}

/// Live `reqwest`-backed Hydra JSON fetcher with retries.
#[derive(Debug, Clone)]
pub struct HttpHydraFetcher {
    client: Client,
}

impl HttpHydraFetcher {
    /// Construct a new Hydra fetcher with a 30s timeout and 5x2s retries.
    ///
    /// # Errors
    /// Returns [`NotifyError::HttpClient`] if the HTTP client fails to build.
    pub fn new() -> Result<Self, NotifyError> {
        let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
        Ok(Self { client })
    }
}

impl HydraFetcher for HttpHydraFetcher {
    async fn fetch_json(&self, url: &str) -> Result<Value, NotifyError> {
        let mut last_err = String::new();
        for attempt in 0..HYDRA_FETCH_RETRIES {
            let (retryable, message) = match self
                .client
                .get(url)
                .header("Accept", "application/json")
                .send()
                .await
            {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        match read_bounded_http_body(resp, MAX_HYDRA_RESPONSE_BYTES).await {
                            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                                Ok(json) => return Ok(json),
                                Err(err) => (false, format!("invalid Hydra JSON: {err}")),
                            },
                            Err(ReadBodyError::Http(err)) => {
                                (err.is_timeout() || err.is_body(), err.to_string())
                            }
                            Err(err @ ReadBodyError::TooLarge { .. }) => (false, err.to_string()),
                        }
                    } else {
                        let retryable =
                            status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
                        (retryable, format!("HTTP status {status}"))
                    }
                }
                Err(err) => (err.is_connect() || err.is_timeout(), err.to_string()),
            };
            last_err = message;
            if !retryable || attempt + 1 >= HYDRA_FETCH_RETRIES {
                break;
            }
            tokio::time::sleep(HYDRA_RETRY_DELAY).await;
        }
        Err(NotifyError::HydraFetch {
            url: url.to_owned(),
            message: last_err,
        })
    }
}

/// Abstract SSH commit signature verifier for offline tests.
pub trait CommitVerifier: Send + Sync {
    fn verify(
        &self,
        repo: &str,
        rev: &str,
        allowed_signers: &Path,
        clone_url: Option<&str>,
    ) -> impl Future<Output = Result<(), NotifyError>> + Send;
}

/// Real `git` + SSH allowed-signers verifier.
#[derive(Debug, Default, Clone, Copy)]
pub struct GitCommitVerifier;

impl CommitVerifier for GitCommitVerifier {
    async fn verify(
        &self,
        repo: &str,
        rev: &str,
        allowed_signers: &Path,
        clone_url: Option<&str>,
    ) -> Result<(), NotifyError> {
        verify_commit_signature(repo, rev, allowed_signers, clone_url, GIT_RETRY_DELAY).await
    }
}

fn is_strict_sha40(rev: &str) -> bool {
    rev.len() == 40
        && rev
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate an `owner/repo` GitHub repository slug.
#[must_use]
pub fn is_valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    let valid_seg = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && !matches!(s, "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    valid_seg(owner) && valid_seg(name)
}

fn validate_remote_url(remote_url: &str, allow_file: bool) -> Result<(), NotifyError> {
    if remote_url.is_empty()
        || remote_url.starts_with('-')
        || remote_url
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy: invalid git remote URL {remote_url:?}"
        )));
    }
    let parsed = Url::parse(remote_url).map_err(|_| {
        NotifyError::Signature(format!(
            "Refusing to deploy: malformed git remote URL {remote_url:?}"
        ))
    })?;
    match parsed.scheme() {
        "https" if parsed.has_host() => Ok(()),
        "file" if allow_file => Ok(()),
        scheme => Err(NotifyError::Signature(format!(
            "Refusing to deploy: disallowed git remote scheme {scheme:?}"
        ))),
    }
}

fn truncate_stderr(bytes: &[u8]) -> String {
    let slice = &bytes[..bytes.len().min(MAX_STDERR_BYTES)];
    String::from_utf8_lossy(slice)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn git_cmd(repo_dir: Option<&Path>, allow_file: bool) -> Command {
    let mut cmd = Command::new("git");
    if let Some(dir) = repo_dir {
        cmd.arg("-C").arg(dir);
    }
    cmd.args(["-c", "protocol.ext.allow=never"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_ALLOW_PROTOCOL",
            if allow_file { "https:file" } else { "https" },
        )
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

async fn run_git(
    mut cmd: Command,
    timeout: Duration,
    label: &str,
) -> Result<std::process::Output, NotifyError> {
    tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| NotifyError::Signature(format!("{label} timed out after {timeout:?}")))?
        .map_err(|err| NotifyError::Signature(format!("failed to run {label}: {err}")))
}

async fn verify_in_temp_dir(
    repo_dir: &Path,
    remote_url: &str,
    rev: &str,
    allowed_signers: &Path,
    allow_file: bool,
    retry_delay: Duration,
) -> Result<(), NotifyError> {
    let mut init = git_cmd(None, allow_file);
    init.args(["init", "--bare", "-q", "--"]).arg(repo_dir);
    let init_out = run_git(init, GIT_CMD_TIMEOUT, "git init").await?;
    if !init_out.status.success() {
        let detail = truncate_stderr(&init_out.stderr);
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy commit {rev}: failed to initialize verification repository: {detail}"
        )));
    }

    let mut last_stderr = String::new();
    let mut fetched = false;
    for attempt in 0..GIT_FETCH_RETRIES {
        let mut fetch = git_cmd(Some(repo_dir), allow_file);
        fetch.args([
            "fetch",
            "-q",
            "--depth=1",
            "--filter=blob:none",
            "--no-tags",
            "--",
            remote_url,
            rev,
        ]);
        let fetch_out = run_git(fetch, GIT_FETCH_TIMEOUT, "git fetch").await?;
        if fetch_out.status.success() {
            fetched = true;
            break;
        }
        last_stderr = truncate_stderr(&fetch_out.stderr);
        if attempt + 1 < GIT_FETCH_RETRIES {
            tokio::time::sleep(retry_delay).await;
        }
    }
    if !fetched {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy commit {rev}: failed to fetch commit for signature verification: {last_stderr}"
        )));
    }

    let allowed_cfg = format!("gpg.ssh.allowedSignersFile={}", allowed_signers.display());
    let mut verify = git_cmd(Some(repo_dir), allow_file);
    verify.args([
        "-c",
        "gpg.format=ssh",
        "-c",
        &allowed_cfg,
        "verify-commit",
        "--",
        rev,
    ]);
    let verify_out = run_git(verify, GIT_CMD_TIMEOUT, "git verify-commit").await?;
    if !verify_out.status.success() {
        let detail = truncate_stderr(&verify_out.stderr);
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy commit {rev}: missing or untrusted SSH signature: {detail}"
        )));
    }
    Ok(())
}

/// Fetch `rev` into a bare temp repo and verify its SSH signature.
///
/// # Errors
/// Returns [`NotifyError::Signature`] if inputs are invalid, initializing the temp repo,
/// fetching, or verifying the commit signature fails.
pub async fn verify_commit_signature(
    repo: &str,
    rev: &str,
    allowed_signers: &Path,
    clone_url: Option<&str>,
    retry_delay: Duration,
) -> Result<(), NotifyError> {
    if !is_valid_repo(repo) {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy: invalid repository name {repo:?}"
        )));
    }
    if !is_strict_sha40(rev) {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy: invalid commit SHA {rev:?}"
        )));
    }
    let allow_file = clone_url.is_some();
    let default_url = format!("https://github.com/{repo}.git");
    let remote_url = clone_url.unwrap_or(&default_url);
    validate_remote_url(remote_url, allow_file)?;

    let tmp = tempfile::Builder::new()
        .prefix("nix-deploy-verify-")
        .tempdir()
        .map_err(|err| NotifyError::Signature(format!("failed to create temp dir: {err}")))?;
    let repo_dir = tmp.path().join("repo.git");
    let result = verify_in_temp_dir(
        &repo_dir,
        remote_url,
        rev,
        allowed_signers,
        allow_file,
        retry_delay,
    )
    .await;
    let _ = tokio::task::spawn_blocking(move || drop(tmp)).await;
    result
}

#[derive(Deserialize)]
struct HydraEvent {
    #[serde(rename = "buildStatus")]
    build_status: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    build: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    id: Option<u64>,
    jobset: Option<String>,
}

#[derive(Deserialize)]
struct HydraBuildInfo {
    #[serde(default)]
    jobsetevals: Vec<u64>,
}

#[derive(Deserialize)]
struct HydraEvalInfo {
    flake: Option<String>,
    jobset: Option<String>,
}

/// Notification input payload passed to [`run_notify`].
#[derive(Debug, Clone)]
pub struct NotifyInput<'a> {
    pub hydra_json: &'a str,
    pub runlog_uuid: Option<String>,
}

/// Read a bounded UTF-8 `HYDRA_JSON` file on the caller side (matching `hydra-queue-runner` ownership).
///
/// # Errors
/// Returns [`NotifyError::ReadHydraJson`] if opening, reading, UTF-8 decoding, or size validation fails.
pub fn read_bounded_hydra_json_file(path: impl AsRef<Path>) -> Result<String, NotifyError> {
    use std::io::Read;

    let path = path.as_ref();
    let file = std::fs::File::open(path).map_err(|source| NotifyError::ReadHydraJson {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buf = Vec::new();
    let limit = u64::try_from(MAX_HYDRA_JSON_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|source| NotifyError::ReadHydraJson {
            path: path.to_path_buf(),
            source,
        })?;
    if buf.len() > MAX_HYDRA_JSON_BYTES {
        return Err(NotifyError::ReadHydraJson {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("HYDRA_JSON exceeds {MAX_HYDRA_JSON_BYTES} byte limit"),
            ),
        });
    }
    String::from_utf8(buf).map_err(|err| NotifyError::ReadHydraJson {
        path: path.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
    })
}

async fn select_eval_and_rev<F: HydraFetcher>(
    fetcher: &F,
    hydra_api_base: &str,
    repo: &str,
    event_jobset: Option<&str>,
    jobsetevals: &[u64],
) -> Result<Option<(u64, String)>, NotifyError> {
    if jobsetevals.is_empty() {
        return Ok(None);
    }
    let mut candidates = jobsetevals.to_vec();
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    candidates.dedup();
    if candidates.len() > 1 {
        tracing::debug!(
            ?candidates,
            event_jobset,
            "build belongs to multiple evals; selecting newest matching eval"
        );
    }
    let mut fallback: Option<(u64, String)> = None;
    for eval_id in candidates {
        let eval_value = fetcher
            .fetch_json(&format!("{hydra_api_base}/eval/{eval_id}"))
            .await?;
        let Ok(info) = serde_json::from_value::<HydraEvalInfo>(eval_value) else {
            tracing::warn!(eval_id, "malformed eval JSON; rev unavailable");
            fallback.get_or_insert_with(|| (eval_id, String::new()));
            continue;
        };
        if let Some(expected_jobset) = event_jobset
            && info.jobset.as_deref().is_some_and(|j| j != expected_jobset)
        {
            continue;
        }
        let rev = info
            .flake
            .as_deref()
            .and_then(|flake| extract_flake_rev_for_repo(flake, repo))
            .unwrap_or_else(|| {
                tracing::warn!(
                    eval_id,
                    repo,
                    "could not extract matching flake revision from eval JSON"
                );
                String::new()
            });
        if !rev.is_empty() {
            return Ok(Some((eval_id, rev)));
        }
        fallback.get_or_insert((eval_id, rev));
    }
    Ok(fallback)
}

async fn verify_notify_signature<V: CommitVerifier>(
    cfg: &NotifyConfig,
    verifier: &V,
    eval_id: u64,
    rev: &str,
    err_log: &(dyn Fn(&str) + Send + Sync),
) -> bool {
    if !cfg.verify_signature {
        return true;
    }
    if rev.is_empty() {
        err_log(&format!(
            "Refusing to deploy: could not resolve commit SHA for evaluation {eval_id}"
        ));
        return false;
    }
    let Some(allowed_signers) = cfg.allowed_signers.as_deref() else {
        err_log(
            "Refusing to deploy: --allowed-signers is required when signature verification is enabled",
        );
        return false;
    };
    if let Err(err) = verifier
        .verify(&cfg.repo, rev, allowed_signers, cfg.clone_url.as_deref())
        .await
    {
        err_log(&err.to_string());
        return false;
    }
    true
}

/// Process a Hydra `RunCommand` notification and dispatch deployments via `orchestrator`.
///
/// # Errors
/// Returns [`NotifyError`] if reading/parsing `hydra.json`, querying Hydra, or persisting fails.
pub async fn run_notify<G, F, V>(
    cfg: &NotifyConfig,
    input: NotifyInput<'_>,
    orch: &Orchestrator<G>,
    fetcher: &F,
    verifier: &V,
    log: &(dyn Fn(&str) + Send + Sync),
    err_log: &(dyn Fn(&str) + Send + Sync),
) -> Result<i32, NotifyError>
where
    G: GitHubApi,
    F: HydraFetcher,
    V: CommitVerifier,
{
    let NotifyInput {
        hydra_json,
        runlog_uuid,
    } = input;
    if hydra_json.len() > MAX_HYDRA_JSON_BYTES {
        return Err(NotifyError::HydraJsonTooLarge {
            max: MAX_HYDRA_JSON_BYTES,
        });
    }
    let payload: Value = serde_json::from_str(hydra_json)
        .map_err(|source| NotifyError::ParseHydraJson { source })?;
    let event = match serde_json::from_value::<HydraEvent>(payload) {
        Ok(ev) => ev,
        Err(err) => {
            tracing::warn!(error = %err, "ignoring malformed HYDRA_JSON payload");
            err_log(&format!("Ignoring malformed HYDRA_JSON payload: {err}"));
            return Ok(0);
        }
    };
    if event.build_status != Some(0) {
        if event.build_status.is_none() {
            tracing::warn!("ignoring HYDRA_JSON missing buildStatus");
        }
        return Ok(0);
    }
    let Some(req_build_id) = event.build.or(event.id) else {
        tracing::warn!("ignoring HYDRA_JSON missing build/id");
        return Ok(0);
    };

    let hydra_api_base = cfg.hydra_api.trim_end_matches('/');
    let hydra_web_base = cfg.hydra_url.trim_end_matches('/');
    let build_info: HydraBuildInfo = fetcher
        .fetch_json(&format!("{hydra_api_base}/build/{req_build_id}"))
        .await
        .and_then(|v| {
            serde_json::from_value(v).map_err(|_| NotifyError::HydraFetch {
                url: format!("{hydra_api_base}/build/{req_build_id}"),
                message: "invalid build info JSON".to_owned(),
            })
        })?;
    let Some((eval_id, rev)) = select_eval_and_rev(
        fetcher,
        hydra_api_base,
        &cfg.repo,
        event.jobset.as_deref(),
        &build_info.jobsetevals,
    )
    .await?
    else {
        err_log(&format!(
            "Failed to resolve evaluation ID for build {req_build_id}"
        ));
        return Ok(1);
    };
    if !verify_notify_signature(cfg, verifier, eval_id, &rev, err_log).await {
        return Ok(1);
    }

    let log_url = build_runlog_url(hydra_web_base, req_build_id, runlog_uuid.as_deref());
    let builds_json = fetcher
        .fetch_json(&format!("{hydra_api_base}/eval/{eval_id}/builds"))
        .await?;
    if !builds_json.is_array() {
        tracing::warn!(
            eval_id,
            "Hydra eval builds payload is not an array; skipping"
        );
        err_log(&format!(
            "Hydra eval {eval_id} builds payload was not an array"
        ));
        return Ok(0);
    }
    let builds = extract_host_builds(&builds_json, orch.self_host.as_deref());
    orch.dispatch_batch(
        &builds,
        &BatchContext {
            rev,
            req_build_id,
            runlog_uuid,
            log_url,
            hydra_web_base: hydra_web_base.to_owned(),
        },
        log,
    )
    .await?;
    Ok(0)
}
