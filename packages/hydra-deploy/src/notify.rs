//! Hydra `RunCommand` notification handling and SSH commit signature verification.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use backon::{ConstantBuilder, Retryable};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;
use tracing::{error, info, warn};

use crate::format::{
    build_runlog_url, current_epoch_secs, detect_runlog_uuid, extract_flake_rev,
    extract_host_builds, format_queued_check_output, is_sha40, non_empty, parse_config_value,
    short_store_hash, truncate_description, utc_now_iso,
};
use crate::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, UpdateCheckRun,
};
use crate::models::{
    Bucket, CheckOutput, CheckRunConclusion, CheckRunStatus, DeployMeta, DeploymentState,
    HostBuild, deserialize_opt_u64,
};
use crate::nats::{NatsError, NatsStore, get_json, put_json};

const HYDRA_FETCH_RETRIES: usize = 5;
const HYDRA_RETRY_DELAY: Duration = Duration::from_secs(2);
const GIT_FETCH_RETRIES: usize = 3;
const GIT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Errors emitted while processing a Hydra notification.
#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("failed to read Hydra JSON {path}: {source}")]
    ReadHydraJson {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse Hydra JSON {path}: {source}")]
    ParseHydraJson {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to fetch Hydra API {url}: {message}")]
    HydraFetch { url: String, message: String },
    #[error("failed to initialize HTTP client: {0}")]
    HttpClient(#[from] reqwest::Error),
    #[error("failed to resolve evaluation ID for build {build_id}")]
    MissingEvalId { build_id: u64 },
    #[error("refusing to deploy: could not resolve commit SHA for evaluation {eval_id}")]
    MissingCommitSha { eval_id: u64 },
    #[error("{0}")]
    Signature(String),
    #[error("failed to publish deployment(s) to NATS for: {}", failed_hosts.join(", "))]
    PublishFailed { failed_hosts: Vec<String> },
    #[error(transparent)]
    Nats(#[from] NatsError),
}

/// SSH signature verification policy for commits resolved from Hydra evaluations.
#[derive(Debug, Clone)]
pub enum SignatureVerification {
    Disabled,
    Enabled {
        allowed_signers: PathBuf,
        clone_url: Option<String>,
    },
}

/// Configuration for [`Notifier`].
#[derive(Debug, Clone)]
pub struct NotifyConfig {
    pub hydra_json_path: PathBuf,
    pub hydra_api: String,
    pub hydra_url: String,
    pub repo: String,
    pub signature_verification: SignatureVerification,
    pub runlog_uuid_override: Option<String>,
}

/// Abstract Hydra HTTP JSON fetcher for offline tests.
pub trait HydraFetcher: Send + Sync {
    fn fetch_json(&self, url: &str) -> impl Future<Output = Result<Value, NotifyError>> + Send;
}

/// Live `reqwest`-backed Hydra JSON fetcher with retries.
#[derive(Debug, Clone)]
pub struct HttpHydraFetcher {
    client: Client,
    retries: usize,
    backoff: Duration,
}

impl HttpHydraFetcher {
    /// Construct a new Hydra fetcher with a 30s timeout and 5x2s retries.
    ///
    /// # Errors
    /// Returns [`NotifyError::HttpClient`] if the HTTP client fails to build.
    pub fn new() -> Result<Self, NotifyError> {
        let client = Client::builder().timeout(Duration::from_secs(30)).build()?;
        Ok(Self {
            client,
            retries: HYDRA_FETCH_RETRIES,
            backoff: HYDRA_RETRY_DELAY,
        })
    }
}

impl HydraFetcher for HttpHydraFetcher {
    async fn fetch_json(&self, url: &str) -> Result<Value, NotifyError> {
        fetch_hydra_json(&self.client, url, self.retries, self.backoff).await
    }
}

/// Fetch JSON from Hydra's local HTTP API with fixed-delay retries.
///
/// # Errors
/// Returns [`NotifyError::HydraFetch`] if all attempts fail.
pub async fn fetch_hydra_json(
    client: &Client,
    url: &str,
    retries: usize,
    backoff: Duration,
) -> Result<Value, NotifyError> {
    let attempt = || async {
        client
            .get(url)
            .header("Accept", "application/json")
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await
    };
    let policy = ConstantBuilder::default()
        .with_delay(backoff)
        .with_max_times(retries.saturating_sub(1));
    attempt
        .retry(policy)
        .await
        .map_err(|err| NotifyError::HydraFetch {
            url: url.to_owned(),
            message: err.to_string(),
        })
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

fn git_cmd(repo_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    if let Some(dir) = repo_dir {
        cmd.arg("-C").arg(dir);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

async fn run_git(mut cmd: Command, action: &str) -> Result<Output, NotifyError> {
    cmd.output()
        .await
        .map_err(|err| NotifyError::Signature(format!("failed to run git {action}: {err}")))
}

fn format_git_failure(prefix: &str, stderr: &[u8]) -> NotifyError {
    let detail = String::from_utf8_lossy(stderr);
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        NotifyError::Signature(prefix.to_owned())
    } else {
        NotifyError::Signature(format!("{prefix}: {trimmed}"))
    }
}

/// Fetch `rev` into a bare temp repo and verify its SSH signature.
///
/// # Errors
/// Returns [`NotifyError::Signature`] if initializing the temp repo, fetching,
/// or verifying the commit signature fails.
pub async fn verify_commit_signature(
    repo: &str,
    rev: &str,
    allowed_signers: &Path,
    clone_url: Option<&str>,
    retry_delay: Duration,
) -> Result<(), NotifyError> {
    let default_url = format!("https://github.com/{repo}.git");
    let remote_url = clone_url.unwrap_or(&default_url);
    let tmp = tempfile::Builder::new()
        .prefix("hydra-deploy-verify-")
        .tempdir()
        .map_err(|err| NotifyError::Signature(format!("failed to create temp dir: {err}")))?;
    let repo_dir = tmp.path().join("repo.git");

    let mut init_cmd = git_cmd(None);
    init_cmd.args(["init", "--bare", "-q"]).arg(&repo_dir);
    let init_out = run_git(init_cmd, "init").await?;
    if !init_out.status.success() {
        return Err(format_git_failure(
            &format!(
                "Refusing to deploy commit {rev}: failed to initialize verification repository"
            ),
            &init_out.stderr,
        ));
    }

    let fetch_attempt = || async {
        let mut cmd = git_cmd(Some(&repo_dir));
        cmd.args([
            "fetch",
            "-q",
            "--depth=1",
            "--filter=blob:none",
            "--no-tags",
            remote_url,
            rev,
        ]);
        let output = run_git(cmd, "fetch").await?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format_git_failure(
                &format!(
                    "Refusing to deploy commit {rev}: failed to fetch commit for signature verification"
                ),
                &output.stderr,
            ))
        }
    };
    let fetch_policy = ConstantBuilder::default()
        .with_delay(retry_delay)
        .with_max_times(GIT_FETCH_RETRIES - 1);
    fetch_attempt.retry(fetch_policy).await?;

    let mut allowed_cfg = OsString::from("gpg.ssh.allowedSignersFile=");
    allowed_cfg.push(allowed_signers);
    let mut verify_cmd = git_cmd(Some(&repo_dir));
    verify_cmd
        .args(["-c", "gpg.format=ssh", "-c"])
        .arg(allowed_cfg)
        .args(["verify-commit", rev]);
    let verify_out = run_git(verify_cmd, "verify-commit").await?;
    if !verify_out.status.success() {
        return Err(format_git_failure(
            &format!("Refusing to deploy commit {rev}: missing or untrusted SSH signature"),
            &verify_out.stderr,
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct HydraEvent {
    #[serde(rename = "buildStatus")]
    build_status: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    build: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    id: Option<u64>,
}

#[derive(Deserialize)]
struct HydraBuildInfo {
    #[serde(default)]
    jobsetevals: Vec<u64>,
}

#[derive(Deserialize)]
struct HydraEvalInfo {
    flake: Option<String>,
}

struct RunContext<'a> {
    rev: &'a str,
    req_build_id: u64,
    runlog_uuid: Option<&'a str>,
    log_url: &'a str,
    hydra_web_base: &'a str,
}

/// Service orchestrating a single Hydra `RunCommand` notification.
pub struct Notifier<'a, G, S, F, V> {
    cfg: &'a NotifyConfig,
    nats: &'a S,
    gh: &'a G,
    fetcher: &'a F,
    verifier: &'a V,
    now_fn: fn() -> i64,
}

impl<'a, G, S, F, V> Notifier<'a, G, S, F, V>
where
    G: GitHubApi,
    S: NatsStore,
    F: HydraFetcher,
    V: CommitVerifier,
{
    /// Construct a notifier using the system UTC clock.
    #[must_use]
    pub const fn new(
        cfg: &'a NotifyConfig,
        nats: &'a S,
        gh: &'a G,
        fetcher: &'a F,
        verifier: &'a V,
    ) -> Self {
        Self {
            cfg,
            nats,
            gh,
            fetcher,
            verifier,
            now_fn: current_epoch_secs,
        }
    }

    /// Override the clock source (useful in tests).
    #[must_use]
    pub const fn with_clock(mut self, now_fn: fn() -> i64) -> Self {
        self.now_fn = now_fn;
        self
    }

    /// Process a Hydra `RunCommand` notification and dispatch deployments to NATS and GitHub.
    ///
    /// # Errors
    /// Returns [`NotifyError`] if reading/parsing `hydra.json`, fetching required Hydra API data,
    /// resolving evaluation/commit metadata, verifying the commit signature, initializing NATS
    /// buckets, or publishing one or more host configs to NATS fails.
    pub async fn run(&self) -> Result<(), NotifyError> {
        let raw = tokio::fs::read_to_string(&self.cfg.hydra_json_path)
            .await
            .map_err(|source| NotifyError::ReadHydraJson {
                path: self.cfg.hydra_json_path.clone(),
                source,
            })?;
        let payload: Value =
            serde_json::from_str(&raw).map_err(|source| NotifyError::ParseHydraJson {
                path: self.cfg.hydra_json_path.clone(),
                source,
            })?;
        let Ok(event) = HydraEvent::deserialize(&payload) else {
            return Ok(());
        };
        if event.build_status != Some(0) {
            return Ok(());
        }
        let Some(req_build_id) = event.build.or(event.id) else {
            return Ok(());
        };

        let hydra_api_base = self.cfg.hydra_api.trim_end_matches('/');
        let hydra_web_base = self.cfg.hydra_url.trim_end_matches('/');
        let build_url = format!("{hydra_api_base}/build/{req_build_id}");
        let build_info: HydraBuildInfo =
            self.fetcher.fetch_json(&build_url).await.and_then(|v| {
                HydraBuildInfo::deserialize(&v).map_err(|_| NotifyError::HydraFetch {
                    url: build_url.clone(),
                    message: "invalid build info JSON".to_owned(),
                })
            })?;
        let Some(eval_id) = build_info.jobsetevals.into_iter().max() else {
            return Err(NotifyError::MissingEvalId {
                build_id: req_build_id,
            });
        };

        let rev = self
            .fetcher
            .fetch_json(&format!("{hydra_api_base}/eval/{eval_id}"))
            .await
            .ok()
            .and_then(|v| HydraEvalInfo::deserialize(&v).ok())
            .and_then(|info| info.flake)
            .and_then(|flake| extract_flake_rev(&flake).map(str::to_owned))
            .unwrap_or_default();

        if let SignatureVerification::Enabled {
            allowed_signers,
            clone_url,
        } = &self.cfg.signature_verification
        {
            if rev.is_empty() {
                return Err(NotifyError::MissingCommitSha { eval_id });
            }
            self.verifier
                .verify(&self.cfg.repo, &rev, allowed_signers, clone_url.as_deref())
                .await?;
        }

        let runlog_uuid = self
            .cfg
            .runlog_uuid_override
            .clone()
            .or_else(|| detect_runlog_uuid("/proc/self/fd/1"));
        let log_url = build_runlog_url(hydra_web_base, req_build_id, runlog_uuid.as_deref());
        self.nats.ensure_all_buckets().await?;

        let builds_json = self
            .fetcher
            .fetch_json(&format!("{hydra_api_base}/eval/{eval_id}/builds"))
            .await?;
        let run = RunContext {
            rev: &rev,
            req_build_id,
            runlog_uuid: runlog_uuid.as_deref(),
            log_url: &log_url,
            hydra_web_base,
        };
        let mut failed_hosts = Vec::new();
        for entry in extract_host_builds(&builds_json) {
            if !self.publish_host(&run, &entry).await {
                failed_hosts.push(entry.host);
            }
        }
        if failed_hosts.is_empty() {
            Ok(())
        } else {
            Err(NotifyError::PublishFailed { failed_hosts })
        }
    }

    async fn skip_previous_check_run(
        &self,
        host: &str,
        mut meta: DeployMeta,
        desc: &str,
        new_label: &str,
        now_iso: &str,
    ) {
        let Some(check_id) = meta.check_run_id.filter(|_| !meta.check_run_completed) else {
            return;
        };
        let update_res = self
            .gh
            .update_check_run(
                &self.cfg.repo,
                check_id,
                UpdateCheckRun {
                    status: Some(CheckRunStatus::Completed),
                    conclusion: Some(CheckRunConclusion::Skipped),
                    details_url: non_empty(meta.log_url.as_deref()),
                    completed_at: Some(now_iso),
                    output: Some(CheckOutput {
                        title: truncate_description(desc, 140),
                        summary: format!(
                            "Deployment for `{host}` was superseded by `{new_label}` before the host started switching."
                        ),
                        text: None,
                    }),
                },
            )
            .await;
        match update_res {
            Ok(()) => {
                meta.check_run_completed = true;
                meta.last_check_key = Some("superseded".to_owned());
                if let Some(orig_id) = meta.deployment_id
                    && let Err(err) = put_json(
                        self.nats,
                        Bucket::DeployMeta,
                        &format!("dep_{orig_id}"),
                        &meta,
                    )
                    .await
                {
                    warn!(host, deployment_id = orig_id, error = %err, "failed to persist superseded meta");
                }
            }
            Err(err) => {
                warn!(host, check_run_id = check_id, error = %err, "failed to skip previous check run");
            }
        }
    }

    async fn supersede_previous_queued(
        &self,
        host: &str,
        prev_dep_id: Option<u64>,
        new_rev: &str,
        now_iso: &str,
    ) {
        let mut prev_meta: Option<DeployMeta> =
            get_json(self.nats, Bucket::DeployMeta, &format!("host_{host}")).await;
        if let Some(prev_dep) = prev_dep_id
            && prev_meta.as_ref().and_then(|m| m.deployment_id) != Some(prev_dep)
            && let Some(dep_meta) =
                get_json(self.nats, Bucket::DeployMeta, &format!("dep_{prev_dep}")).await
        {
            prev_meta = Some(dep_meta);
        }

        let Some(target_dep_id) = prev_meta
            .as_ref()
            .map(|m| m.effective_deployment_id(0))
            .filter(|&id| id != 0)
            .or(prev_dep_id)
        else {
            return;
        };
        let prev_state = match self
            .gh
            .get_latest_deployment_status(&self.cfg.repo, target_dep_id)
            .await
        {
            Ok((state, _)) => state,
            Err(err) => {
                warn!(host, deployment_id = target_dep_id, error = %err, "failed to inspect previous deployment");
                return;
            }
        };
        if prev_state != Some(DeploymentState::Queued) {
            return;
        }

        let short_rev: String = new_rev.chars().take(8).collect();
        let new_label = if short_rev.is_empty() {
            "newer build"
        } else {
            &short_rev
        };
        let desc = format!("Superseded by {new_label}");
        if let Err(err) = self
            .gh
            .create_deployment_status(
                &self.cfg.repo,
                target_dep_id,
                CreateDeploymentStatus {
                    state: DeploymentState::Inactive,
                    description: &desc,
                    log_url: prev_meta
                        .as_ref()
                        .and_then(|m| non_empty(m.log_url.as_deref())),
                    environment_url: prev_meta
                        .as_ref()
                        .and_then(|m| non_empty(m.environment_url.as_deref())),
                    auto_inactive: None,
                },
            )
            .await
        {
            warn!(host, deployment_id = target_dep_id, error = %err, "failed to mark previous deployment inactive");
        }

        if let Some(meta) = prev_meta {
            self.skip_previous_check_run(host, meta, &desc, new_label, now_iso)
                .await;
        }
    }

    async fn create_deployment_meta(
        &self,
        run: &RunContext<'_>,
        entry: &HostBuild,
        short_hash: &str,
        env_url: &str,
        now_ts: i64,
        now_iso: &str,
    ) -> Option<DeployMeta> {
        let host = &entry.host;
        let dep_ref = if run.rev.is_empty() { "main" } else { run.rev };
        let dep_id = match self
            .gh
            .create_deployment(
                &self.cfg.repo,
                CreateDeployment {
                    ref_name: dep_ref,
                    environment: host,
                    description: &entry.store_path,
                },
            )
            .await
        {
            Ok(id) => id,
            Err(err) => {
                warn!(host, error = %err, "failed to create GitHub deployment");
                return None;
            }
        };

        if let Err(err) = self
            .gh
            .create_deployment_status(
                &self.cfg.repo,
                dep_id,
                CreateDeploymentStatus {
                    state: DeploymentState::Queued,
                    description: &format!("Queued for {host} ({short_hash})"),
                    log_url: Some(run.log_url),
                    environment_url: Some(env_url),
                    auto_inactive: None,
                },
            )
            .await
        {
            warn!(host, deployment_id = dep_id, error = %err, "failed to post queued status");
        }

        let mut meta = DeployMeta {
            host: Some(host.clone()),
            rev: non_empty(Some(run.rev)).map(str::to_owned),
            store_path: Some(entry.store_path.clone()),
            build_id: Some(entry.build_id),
            req_build_id: Some(run.req_build_id),
            runlog_uuid: run.runlog_uuid.map(str::to_owned),
            log_url: Some(run.log_url.to_owned()),
            environment_url: Some(env_url.to_owned()),
            deployment_id: Some(dep_id),
            active_deployment_id: Some(dep_id),
            check_run_id: None,
            check_run_completed: false,
            last_check_key: Some("queued".to_owned()),
            queued_at: Some(now_ts),
            timed_out: false,
        };

        if is_sha40(run.rev) {
            let dep_id_str = dep_id.to_string();
            let check_name = format!("deploy/{host}");
            let output = format_queued_check_output(&meta);
            match self
                .gh
                .create_check_run(
                    &self.cfg.repo,
                    CreateCheckRun {
                        name: &check_name,
                        head_sha: run.rev,
                        status: CheckRunStatus::Queued,
                        conclusion: None,
                        details_url: Some(run.log_url),
                        external_id: Some(&dep_id_str),
                        started_at: Some(now_iso),
                        completed_at: None,
                        output: Some(output),
                    },
                )
                .await
            {
                Ok(check_id) => meta.check_run_id = Some(check_id),
                Err(err) => {
                    warn!(host, deployment_id = dep_id, error = %err, "failed to create check run");
                }
            }
        }

        self.persist_pair(host, dep_id, &meta).await;
        Some(meta)
    }

    async fn persist_pair(&self, host: &str, dep_id: u64, meta: &DeployMeta) {
        if let Err(err) = put_json(
            self.nats,
            Bucket::DeployMeta,
            &format!("dep_{dep_id}"),
            meta,
        )
        .await
        {
            warn!(host, deployment_id = dep_id, error = %err, "failed to write dep metadata");
        }
        if let Err(err) =
            put_json(self.nats, Bucket::DeployMeta, &format!("host_{host}"), meta).await
        {
            warn!(host, deployment_id = dep_id, error = %err, "failed to write host metadata");
        }
    }

    async fn handle_publish_failure(
        &self,
        run: &RunContext<'_>,
        entry: &HostBuild,
        short_hash: &str,
        env_url: &str,
        meta: Option<DeployMeta>,
    ) {
        let host = &entry.host;
        let Some(mut meta) = meta else {
            return;
        };
        let Some(dep_id) = meta.deployment_id else {
            return;
        };
        if let Err(err) = self
            .gh
            .create_deployment_status(
                &self.cfg.repo,
                dep_id,
                CreateDeploymentStatus {
                    state: DeploymentState::Error,
                    description: &format!("Failed to publish {short_hash} to NATS"),
                    log_url: Some(run.log_url),
                    environment_url: Some(env_url),
                    auto_inactive: None,
                },
            )
            .await
        {
            warn!(host, deployment_id = dep_id, error = %err, "failed to post error status");
        }
        let Some(check_id) = meta.check_run_id else {
            return;
        };
        let completed_at = utc_now_iso((self.now_fn)());
        match self
            .gh
            .update_check_run(
                &self.cfg.repo,
                check_id,
                UpdateCheckRun {
                    status: Some(CheckRunStatus::Completed),
                    conclusion: Some(CheckRunConclusion::Failure),
                    details_url: Some(run.log_url),
                    completed_at: Some(&completed_at),
                    output: Some(CheckOutput {
                        title: truncate_description(
                            &format!("Failed to publish {short_hash} on {host}"),
                            140,
                        ),
                        summary: format!(
                            "Failed to publish `{}` to NATS KV `configs/{host}`.",
                            entry.store_path
                        ),
                        text: None,
                    }),
                },
            )
            .await
        {
            Ok(()) => {
                meta.check_run_completed = true;
                meta.last_check_key = Some("publish_error".to_owned());
                self.persist_pair(host, dep_id, &meta).await;
            }
            Err(err) => {
                warn!(host, check_run_id = check_id, error = %err, "failed to update check run");
            }
        }
    }

    async fn publish_host(&self, run: &RunContext<'_>, entry: &HostBuild) -> bool {
        let host = &entry.host;
        let now_ts = (self.now_fn)();
        let now_iso = utc_now_iso(now_ts);
        let short_hash = short_store_hash(&entry.store_path);
        let env_url = format!("{}/build/{}", run.hydra_web_base, entry.build_id);

        let existing = match self.nats.get(Bucket::Configs, host).await {
            Ok(val) => val,
            Err(err) => {
                warn!(host, error = %err, "failed to read existing config from NATS");
                None
            }
        };
        let (prev_path, prev_dep_id) = parse_config_value(existing.as_deref());
        if prev_path.as_deref() == Some(entry.store_path.as_str()) {
            info!(host, store_path = %entry.store_path, "skipping already-published host config");
            return true;
        }

        self.supersede_previous_queued(host, prev_dep_id, run.rev, &now_iso)
            .await;

        let meta = self
            .create_deployment_meta(run, entry, &short_hash, &env_url, now_ts, &now_iso)
            .await;
        let dep_id = meta.as_ref().and_then(|m| m.deployment_id);
        let config_value = dep_id.map_or_else(
            || format!("{}\n", entry.store_path),
            |id| format!("{} {id} {}\n", entry.store_path, entry.build_id),
        );
        if let Err(err) = self.nats.put(Bucket::Configs, host, &config_value).await {
            error!(host, store_path = %entry.store_path, error = %err, "failed to publish host config to NATS");
            self.handle_publish_failure(run, entry, &short_hash, &env_url, meta)
                .await;
            return false;
        }

        let dep_ref = if run.rev.is_empty() { "main" } else { run.rev };
        info!(
            host,
            store_path = %entry.store_path,
            git_ref = dep_ref,
            deployment_id = ?dep_id,
            "published host config to NATS"
        );
        true
    }
}
