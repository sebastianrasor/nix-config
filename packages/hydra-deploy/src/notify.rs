//! Hydra `RunCommand` notification handling and SSH commit signature verification.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;

use crate::format::{
    build_runlog_url, detect_runlog_uuid, extract_flake_rev, extract_host_builds,
    format_queued_check_output, is_sha40, parse_config_value, short_store_hash,
    truncate_description, utc_now_iso,
};
use crate::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, UpdateCheckRun,
};
use crate::models::{CheckOutput, DeployMeta, HostBuild, deserialize_opt_u64};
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
    #[error("{0}")]
    Signature(String),
    #[error(transparent)]
    Nats(#[from] NatsError),
}

/// Configuration for [`run_notify`].
#[derive(Debug, Clone)]
pub struct NotifyConfig {
    pub hydra_json_path: PathBuf,
    pub hydra_api: String,
    pub hydra_url: String,
    pub repo: String,
    pub verify_signature: bool,
    pub allowed_signers: Option<PathBuf>,
    pub runlog_uuid_override: Option<String>,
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

/// Fetch JSON from Hydra's local HTTP API with simple connection retries.
///
/// # Errors
/// Returns [`NotifyError::HydraFetch`] if all attempts fail.
pub async fn fetch_hydra_json(
    client: &Client,
    url: &str,
    retries: usize,
    backoff: Duration,
) -> Result<Value, NotifyError> {
    let attempts = retries.max(1);
    let mut last_err = String::new();
    for attempt in 0..attempts {
        let res = async {
            client
                .get(url)
                .header("Accept", "application/json")
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await
        }
        .await;
        match res {
            Ok(json) => return Ok(json),
            Err(err) => last_err = err.to_string(),
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(backoff).await;
        }
    }
    Err(NotifyError::HydraFetch {
        url: url.to_owned(),
        message: last_err,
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
        .stderr(Stdio::null());
    cmd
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

    let init_ok = git_cmd(None)
        .args(["init", "--bare", "-q"])
        .arg(&repo_dir)
        .status()
        .await
        .map_err(|err| NotifyError::Signature(format!("failed to run git init: {err}")))?
        .success();
    if !init_ok {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy commit {rev}: failed to initialize verification repository"
        )));
    }

    let mut fetched = false;
    for attempt in 0..GIT_FETCH_RETRIES {
        let ok = git_cmd(Some(&repo_dir))
            .args([
                "fetch",
                "-q",
                "--depth=1",
                "--filter=blob:none",
                "--no-tags",
                remote_url,
                rev,
            ])
            .status()
            .await
            .map_err(|err| NotifyError::Signature(format!("failed to run git fetch: {err}")))?
            .success();
        if ok {
            fetched = true;
            break;
        }
        if attempt + 1 < GIT_FETCH_RETRIES {
            tokio::time::sleep(retry_delay).await;
        }
    }
    if !fetched {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy commit {rev}: failed to fetch commit for signature verification"
        )));
    }

    let allowed_cfg = format!("gpg.ssh.allowedSignersFile={}", allowed_signers.display());
    let verified = git_cmd(Some(&repo_dir))
        .args([
            "-c",
            "gpg.format=ssh",
            "-c",
            &allowed_cfg,
            "verify-commit",
            rev,
        ])
        .status()
        .await
        .map_err(|err| NotifyError::Signature(format!("failed to run git verify-commit: {err}")))?
        .success();
    if !verified {
        return Err(NotifyError::Signature(format!(
            "Refusing to deploy commit {rev}: missing or untrusted SSH signature"
        )));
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

struct SupersedeCtx<'a> {
    repo: &'a str,
    host: &'a str,
    prev_dep_id: Option<u64>,
    new_rev: &'a str,
    now_iso: &'a str,
}

async fn skip_previous_check_run<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    ctx: &SupersedeCtx<'_>,
    mut meta: DeployMeta,
    desc: &str,
    new_label: &str,
    log: &(dyn Fn(&str) + Send + Sync),
) {
    let Some(check_id) = meta.check_run_id.filter(|_| !meta.check_run_completed) else {
        return;
    };
    let update_res = gh
        .update_check_run(
            ctx.repo,
            check_id,
            UpdateCheckRun {
                status: Some("completed"),
                conclusion: Some("skipped"),
                details_url: meta.non_empty_log_url(),
                completed_at: Some(ctx.now_iso),
                output: Some(CheckOutput {
                    title: truncate_description(desc, 140),
                    summary: format!(
                        "Deployment for `{}` was superseded by `{new_label}` before the host started switching.",
                        ctx.host
                    ),
                    text: None,
                }),
            },
        )
        .await;
    match update_res {
        Ok(_) => {
            meta.check_run_completed = true;
            meta.last_check_key = Some("superseded".to_owned());
            if let Some(orig_id) = meta.deployment_id {
                let _ = put_json(nats, "deploy_meta", &format!("dep_{orig_id}"), &meta).await;
            }
        }
        Err(err) => log(&format!(
            "Warning: failed to skip previous check run {check_id} for {}: {err}",
            ctx.host
        )),
    }
}

async fn supersede_previous_queued<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    ctx: SupersedeCtx<'_>,
    log: &(dyn Fn(&str) + Send + Sync),
) {
    let mut prev_meta: Option<DeployMeta> =
        get_json(nats, "deploy_meta", &format!("host_{}", ctx.host)).await;
    if let Some(prev_dep) = ctx.prev_dep_id
        && prev_meta.as_ref().and_then(|m| m.deployment_id) != Some(prev_dep)
        && let Some(dep_meta) = get_json(nats, "deploy_meta", &format!("dep_{prev_dep}")).await
    {
        prev_meta = Some(dep_meta);
    }

    let Some(target_dep_id) = prev_meta
        .as_ref()
        .map(|m| m.effective_deployment_id(0))
        .filter(|&id| id != 0)
        .or(ctx.prev_dep_id)
    else {
        return;
    };
    let prev_state = match gh
        .get_latest_deployment_status(ctx.repo, target_dep_id)
        .await
    {
        Ok((state, _)) => state,
        Err(err) => {
            log(&format!(
                "Warning: failed to inspect previous deployment {target_dep_id} for {}: {err}",
                ctx.host
            ));
            return;
        }
    };
    if prev_state.as_deref() != Some("queued") {
        return;
    }

    let new_label = if ctx.new_rev.is_empty() {
        "newer build"
    } else {
        &ctx.new_rev[..ctx.new_rev.len().min(8)]
    };
    let desc = format!("Superseded by {new_label}");
    if let Err(err) = gh
        .create_deployment_status(
            ctx.repo,
            target_dep_id,
            CreateDeploymentStatus {
                state: "inactive",
                description: &desc,
                log_url: prev_meta.as_ref().and_then(DeployMeta::non_empty_log_url),
                environment_url: prev_meta
                    .as_ref()
                    .and_then(DeployMeta::non_empty_environment_url),
                auto_inactive: None,
            },
        )
        .await
    {
        log(&format!(
            "Warning: failed to mark previous deployment {target_dep_id} inactive: {err}"
        ));
    }

    if let Some(meta) = prev_meta {
        skip_previous_check_run(gh, nats, &ctx, meta, &desc, new_label, log).await;
    }
}

struct PublishCtx<'a> {
    repo: &'a str,
    rev: &'a str,
    req_build_id: u64,
    runlog_uuid: Option<&'a str>,
    log_url: &'a str,
    hydra_web_base: &'a str,
}

struct HostTarget<'a> {
    entry: &'a HostBuild,
    short_hash: String,
    env_url: String,
    now_ts: i64,
    now_iso: String,
}

async fn create_deployment_meta<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    ctx: &PublishCtx<'_>,
    target: &HostTarget<'_>,
    log: &(dyn Fn(&str) + Send + Sync),
) -> Option<DeployMeta> {
    let host = &target.entry.host;
    let dep_ref = if ctx.rev.is_empty() { "main" } else { ctx.rev };
    let dep_id = match gh
        .create_deployment(
            ctx.repo,
            CreateDeployment {
                ref_name: dep_ref,
                environment: host,
                description: &target.entry.store_path,
            },
        )
        .await
    {
        Ok(id) => id,
        Err(err) => {
            log(&format!(
                "Warning: failed to create GitHub deployment for {host}: {err}"
            ));
            return None;
        }
    };

    if let Err(err) = gh
        .create_deployment_status(
            ctx.repo,
            dep_id,
            CreateDeploymentStatus {
                state: "queued",
                description: &format!("Queued for {host} ({})", target.short_hash),
                log_url: Some(ctx.log_url),
                environment_url: Some(&target.env_url),
                auto_inactive: None,
            },
        )
        .await
    {
        log(&format!(
            "Warning: failed to post queued status for {host}: {err}"
        ));
    }

    let mut meta = DeployMeta {
        host: Some(host.clone()),
        rev: Some(ctx.rev.to_owned()),
        store_path: Some(target.entry.store_path.clone()),
        build_id: Some(target.entry.build_id),
        req_build_id: Some(ctx.req_build_id),
        runlog_uuid: ctx.runlog_uuid.map(str::to_owned),
        log_url: Some(ctx.log_url.to_owned()),
        environment_url: Some(target.env_url.clone()),
        deployment_id: Some(dep_id),
        active_deployment_id: Some(dep_id),
        check_run_id: None,
        check_run_completed: false,
        last_check_key: Some("queued".to_owned()),
        queued_at: Some(target.now_ts),
        timed_out: false,
    };

    if is_sha40(ctx.rev) {
        let dep_id_str = dep_id.to_string();
        let check_name = format!("deploy/{host}");
        let output = format_queued_check_output(&meta);
        match gh
            .create_check_run(
                ctx.repo,
                CreateCheckRun {
                    name: &check_name,
                    head_sha: ctx.rev,
                    status: "queued",
                    conclusion: None,
                    details_url: Some(ctx.log_url),
                    external_id: Some(&dep_id_str),
                    started_at: Some(&target.now_iso),
                    completed_at: None,
                    output: Some(output),
                },
            )
            .await
        {
            Ok(check_id) => meta.check_run_id = Some(check_id),
            Err(err) => log(&format!(
                "Warning: failed to create check run for {host}: {err}"
            )),
        }
    }

    let _ = put_json(nats, "deploy_meta", &format!("dep_{dep_id}"), &meta).await;
    let _ = put_json(nats, "deploy_meta", &format!("host_{host}"), &meta).await;
    Some(meta)
}

#[allow(clippy::cast_possible_truncation)]
async fn handle_publish_failure<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    ctx: &PublishCtx<'_>,
    target: &HostTarget<'_>,
    meta: Option<DeployMeta>,
    now_fn: &(dyn Fn() -> f64 + Send + Sync),
    log: &(dyn Fn(&str) + Send + Sync),
) {
    let host = &target.entry.host;
    let Some(mut meta) = meta else {
        return;
    };
    let Some(dep_id) = meta.deployment_id else {
        return;
    };
    if let Err(err) = gh
        .create_deployment_status(
            ctx.repo,
            dep_id,
            CreateDeploymentStatus {
                state: "error",
                description: &format!("Failed to publish {} to NATS", target.short_hash),
                log_url: Some(ctx.log_url),
                environment_url: Some(&target.env_url),
                auto_inactive: None,
            },
        )
        .await
    {
        log(&format!(
            "Warning: failed to post error status for {host}: {err}"
        ));
    }
    let Some(check_id) = meta.check_run_id else {
        return;
    };
    let completed_at = utc_now_iso(now_fn() as i64);
    match gh
        .update_check_run(
            ctx.repo,
            check_id,
            UpdateCheckRun {
                status: Some("completed"),
                conclusion: Some("failure"),
                details_url: Some(ctx.log_url),
                completed_at: Some(&completed_at),
                output: Some(CheckOutput {
                    title: truncate_description(
                        &format!("Failed to publish {} on {host}", target.short_hash),
                        140,
                    ),
                    summary: format!(
                        "Failed to publish `{}` to NATS KV `configs/{host}`.",
                        target.entry.store_path
                    ),
                    text: None,
                }),
            },
        )
        .await
    {
        Ok(_) => {
            meta.check_run_completed = true;
            meta.last_check_key = Some("publish_error".to_owned());
            let _ = put_json(nats, "deploy_meta", &format!("dep_{dep_id}"), &meta).await;
            let _ = put_json(nats, "deploy_meta", &format!("host_{host}"), &meta).await;
        }
        Err(err) => log(&format!(
            "Warning: failed to update check run {check_id} for {host}: {err}"
        )),
    }
}

#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
async fn publish_host<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    ctx: &PublishCtx<'_>,
    entry: &HostBuild,
    now_fn: &(dyn Fn() -> f64 + Send + Sync),
    log: &(dyn Fn(&str) + Send + Sync),
    err_log: &(dyn Fn(&str) + Send + Sync),
) -> bool {
    let host = &entry.host;
    let now_ts = now_fn() as i64;
    let target = HostTarget {
        entry,
        short_hash: short_store_hash(&entry.store_path),
        env_url: format!("{}/build/{}", ctx.hydra_web_base, entry.build_id),
        now_ts,
        now_iso: utc_now_iso(now_ts),
    };
    let existing = nats.get("configs", host).await;
    let (prev_path, prev_dep_id) = parse_config_value(existing.as_deref());
    if prev_path.as_deref() == Some(entry.store_path.as_str()) {
        log(&format!(
            "Skipping {host}: {} already published to NATS",
            entry.store_path
        ));
        return true;
    }

    supersede_previous_queued(
        gh,
        nats,
        SupersedeCtx {
            repo: ctx.repo,
            host,
            prev_dep_id,
            new_rev: ctx.rev,
            now_iso: &target.now_iso,
        },
        log,
    )
    .await;

    let meta = create_deployment_meta(gh, nats, ctx, &target, log).await;
    let dep_id = meta.as_ref().and_then(|m| m.deployment_id);
    let config_value = dep_id.map_or_else(
        || format!("{}\n", entry.store_path),
        |id| format!("{} {id} {}\n", entry.store_path, entry.build_id),
    );
    if !nats.put("configs", host, &config_value).await {
        err_log(&format!(
            "Failed to publish {host} -> {} to NATS",
            entry.store_path
        ));
        handle_publish_failure(gh, nats, ctx, &target, meta, now_fn, log).await;
        return false;
    }

    let dep_ref = if ctx.rev.is_empty() { "main" } else { ctx.rev };
    let dep_label = dep_id.map_or_else(|| "none".to_owned(), |id| id.to_string());
    log(&format!(
        "Published {host} -> {} (ref={dep_ref}, deployment={dep_label})",
        entry.store_path
    ));
    true
}

/// Process a Hydra `RunCommand` notification and dispatch deployments to NATS and GitHub.
///
/// # Errors
/// Returns [`NotifyError`] if reading/parsing `hydra.json`, fetching required Hydra API data,
/// or initializing NATS buckets fails. Signature verification failures return `Ok(1)` after
/// writing the reason to `err_log`, matching the Python CLI contract.
#[allow(clippy::too_many_arguments)]
pub async fn run_notify<G, S, F, V>(
    cfg: &NotifyConfig,
    nats: &S,
    gh: &G,
    fetcher: &F,
    verifier: &V,
    now_fn: &(dyn Fn() -> f64 + Send + Sync),
    log: &(dyn Fn(&str) + Send + Sync),
    err_log: &(dyn Fn(&str) + Send + Sync),
) -> Result<i32, NotifyError>
where
    G: GitHubApi,
    S: NatsStore,
    F: HydraFetcher,
    V: CommitVerifier,
{
    let raw = tokio::fs::read_to_string(&cfg.hydra_json_path)
        .await
        .map_err(|source| NotifyError::ReadHydraJson {
            path: cfg.hydra_json_path.clone(),
            source,
        })?;
    let payload: Value =
        serde_json::from_str(&raw).map_err(|source| NotifyError::ParseHydraJson {
            path: cfg.hydra_json_path.clone(),
            source,
        })?;
    let Ok(event) = serde_json::from_value::<HydraEvent>(payload) else {
        return Ok(0);
    };
    if event.build_status != Some(0) {
        return Ok(0);
    }
    let Some(req_build_id) = event.build.or(event.id) else {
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
    let Some(eval_id) = build_info.jobsetevals.into_iter().max() else {
        err_log(&format!(
            "Failed to resolve evaluation ID for build {req_build_id}"
        ));
        return Ok(1);
    };

    let rev = fetcher
        .fetch_json(&format!("{hydra_api_base}/eval/{eval_id}"))
        .await
        .ok()
        .and_then(|v| serde_json::from_value::<HydraEvalInfo>(v).ok())
        .and_then(|info| info.flake)
        .and_then(|flake| extract_flake_rev(&flake).map(str::to_owned))
        .unwrap_or_default();

    if cfg.verify_signature {
        if rev.is_empty() {
            err_log(&format!(
                "Refusing to deploy: could not resolve commit SHA for evaluation {eval_id}"
            ));
            return Ok(1);
        }
        let Some(allowed_signers) = cfg.allowed_signers.as_deref() else {
            err_log(
                "Refusing to deploy: --allowed-signers is required when signature verification is enabled",
            );
            return Ok(1);
        };
        if let Err(err) = verifier
            .verify(&cfg.repo, &rev, allowed_signers, cfg.clone_url.as_deref())
            .await
        {
            err_log(&err.to_string());
            return Ok(1);
        }
    }

    let runlog_uuid = cfg
        .runlog_uuid_override
        .clone()
        .or_else(|| detect_runlog_uuid(Path::new("/proc/self/fd/1")));
    let log_url = build_runlog_url(hydra_web_base, req_build_id, runlog_uuid.as_deref());
    nats.ensure_all_buckets().await?;

    let builds_json = fetcher
        .fetch_json(&format!("{hydra_api_base}/eval/{eval_id}/builds"))
        .await?;
    let ctx = PublishCtx {
        repo: &cfg.repo,
        rev: &rev,
        req_build_id,
        runlog_uuid: runlog_uuid.as_deref(),
        log_url: &log_url,
        hydra_web_base,
    };
    let mut failed = 0;
    for entry in extract_host_builds(&builds_json) {
        if !publish_host(gh, nats, &ctx, &entry, now_fn, log, err_log).await {
            failed = 1;
        }
    }
    Ok(failed)
}
