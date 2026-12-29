//! Per-host serialized GitHub Deployments and Check Runs synchronization.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use deploy_protocol::DeployPhase;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Mutex, mpsc};
use tokio_util::task::TaskTracker;

use crate::format::{
    deployment_fingerprint, diff_hash, format_check_output, format_queued_check_output,
    format_status_description, is_sha40, non_empty, now_epoch_secs, recovery_summary_hash,
    safe_http_url, utc_iso,
};
use crate::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, UpdateCheckRun,
};
use crate::store::{DeploymentRecord, GitHubMetaUpdate, Store, TimeoutState};

const SYNC_QUEUE_CAPACITY: usize = 64;
const MAX_FINGERPRINTS: usize = 500;

/// Configuration shared by GitHub synchronization workers.
#[derive(Debug, Clone)]
pub struct GitHubSyncConfig {
    pub repo: String,
    pub deploy_logs_url: Option<String>,
    pub queued_timeout_secs: u64,
}

#[derive(Debug)]
enum SyncJob {
    CreateQueued {
        deployment_id: u64,
        prev_deployment_id: Option<u64>,
        new_rev: String,
    },
    SyncPhase {
        deployment_id: u64,
    },
    Timeout {
        deployment_id: u64,
    },
    NotifyStaleRestoring {
        deployment_id: u64,
    },
}

pub struct GitHubSync<G: GitHubApi> {
    gh: Arc<G>,
    store: Store,
    cfg: Arc<GitHubSyncConfig>,
    queues: Arc<Mutex<HashMap<String, mpsc::Sender<SyncJob>>>>,
    fingerprints: Arc<Mutex<BTreeMap<u64, String>>>,
    tasks: TaskTracker,
    closing: Arc<AtomicBool>,
}

impl<G: GitHubApi> Clone for GitHubSync<G> {
    fn clone(&self) -> Self {
        Self {
            gh: Arc::clone(&self.gh),
            store: self.store.clone(),
            cfg: Arc::clone(&self.cfg),
            queues: Arc::clone(&self.queues),
            fingerprints: Arc::clone(&self.fingerprints),
            tasks: self.tasks.clone(),
            closing: Arc::clone(&self.closing),
        }
    }
}

impl<G: GitHubApi> std::fmt::Debug for GitHubSync<G> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubSync")
            .field("repo", &self.cfg.repo)
            .finish_non_exhaustive()
    }
}

impl<G: GitHubApi> GitHubSync<G> {
    #[must_use]
    pub fn new(gh: G, store: Store, cfg: GitHubSyncConfig) -> Self {
        Self {
            gh: Arc::new(gh),
            store,
            cfg: Arc::new(cfg),
            queues: Arc::new(Mutex::new(HashMap::new())),
            fingerprints: Arc::new(Mutex::new(BTreeMap::new())),
            tasks: TaskTracker::new(),
            closing: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn enqueue(&self, host: &str, mut job: SyncJob) {
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let mut queues = self.queues.lock().await;
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        if let Some(tx) = queues.get(host) {
            match tx.try_send(job) {
                Ok(()) => return,
                Err(TrySendError::Full(_)) => {
                    tracing::warn!(host, "GitHub sync queue full; dropping job");
                    return;
                }
                Err(TrySendError::Closed(returned)) => job = returned,
            }
        }
        let (tx, mut rx) = mpsc::channel::<SyncJob>(SYNC_QUEUE_CAPACITY);
        let gh = Arc::clone(&self.gh);
        let store = self.store.clone();
        let cfg = Arc::clone(&self.cfg);
        let fps = Arc::clone(&self.fingerprints);
        let queues_ref = Arc::clone(&self.queues);
        let host_name = host.to_owned();
        if tx.try_send(job).is_err() {
            return;
        }
        queues.insert(host_name.clone(), tx);
        drop(queues);

        self.tasks.spawn(async move {
            while let Some(item) = rx.recv().await {
                match item {
                    SyncJob::CreateQueued {
                        deployment_id,
                        prev_deployment_id,
                        new_rev,
                    } => {
                        if let Some(prev_id) = prev_deployment_id {
                            supersede_queued(
                                gh.as_ref(),
                                &store,
                                &cfg.repo,
                                prev_id,
                                &new_rev,
                                now_epoch_secs(),
                            )
                            .await;
                        }
                        create_queued_on_github(gh.as_ref(), &store, &cfg.repo, deployment_id)
                            .await;
                    }
                    SyncJob::SyncPhase { deployment_id } => {
                        sync_deployment_phase(
                            gh.as_ref(),
                            &store,
                            &cfg,
                            &fps,
                            deployment_id,
                            now_epoch_secs(),
                        )
                        .await;
                    }
                    SyncJob::Timeout { deployment_id } => {
                        timeout_deployment(
                            gh.as_ref(),
                            &store,
                            &cfg,
                            deployment_id,
                            now_epoch_secs(),
                        )
                        .await;
                    }
                    SyncJob::NotifyStaleRestoring { deployment_id } => {
                        notify_stale_restoring_on_github(
                            gh.as_ref(),
                            &store,
                            &cfg,
                            deployment_id,
                            now_epoch_secs(),
                        )
                        .await;
                    }
                }
            }
            let mut q = queues_ref.lock().await;
            if q.get(&host_name).is_some_and(mpsc::Sender::is_closed) {
                q.remove(&host_name);
            }
            drop(q);
            tracing::debug!(host = %host_name, "GitHub sync worker exited");
        });
    }

    pub async fn notify_queued(
        &self,
        host: &str,
        deployment_id: u64,
        prev_deployment_id: Option<u64>,
        new_rev: &str,
    ) {
        self.enqueue(
            host,
            SyncJob::CreateQueued {
                deployment_id,
                prev_deployment_id,
                new_rev: new_rev.to_owned(),
            },
        )
        .await;
    }

    pub async fn notify_phase(&self, host: &str, deployment_id: u64) {
        self.enqueue(host, SyncJob::SyncPhase { deployment_id })
            .await;
    }

    pub async fn notify_timeout(&self, host: &str, deployment_id: u64) {
        self.enqueue(host, SyncJob::Timeout { deployment_id }).await;
    }

    pub async fn notify_stale_restoring(&self, host: &str, deployment_id: u64) {
        self.enqueue(host, SyncJob::NotifyStaleRestoring { deployment_id })
            .await;
    }

    /// Close all host sync queues and wait up to `timeout` for in-flight workers to drain.
    pub async fn shutdown(&self, timeout: Duration) {
        self.closing.store(true, Ordering::Release);
        self.queues.lock().await.clear();
        self.tasks.close();
        if tokio::time::timeout(timeout, self.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(?timeout, "GitHub sync shutdown drain timed out");
        }
    }
}

async fn save_meta(store: &Store, dep: &DeploymentRecord) -> anyhow::Result<()> {
    let meta = GitHubMetaUpdate {
        gh_deployment_id: dep.gh_deployment_id,
        gh_active_deployment_id: dep.gh_active_deployment_id,
        check_run_id: dep.check_run_id,
        check_run_completed: dep.check_run_completed,
        last_check_key: dep.last_check_key.clone(),
    };
    let dep_id = dep.id;
    let res = store
        .run(move |s| s.update_github_meta(dep_id, &meta))
        .await;
    if let Err(err) = &res {
        tracing::warn!(deployment_id = dep.id, error = %format!("{err:#}"), "failed to save GitHub meta");
    }
    res
}

async fn insert_fingerprint(fps: &Mutex<BTreeMap<u64, String>>, deployment_id: u64, fp: String) {
    let mut map = fps.lock().await;
    if !map.contains_key(&deployment_id) {
        while map.len() >= MAX_FINGERPRINTS {
            map.pop_first();
        }
    }
    map.insert(deployment_id, fp);
}

fn switch_log_url(cfg: &GitHubSyncConfig, dep: &DeploymentRecord) -> Option<String> {
    let base = non_empty(cfg.deploy_logs_url.as_deref())?;
    let candidate = format!("{}/{}/{}", base.trim_end_matches('/'), dep.host, dep.id);
    safe_http_url(Some(&candidate))
}

/// Supersede a still-queued previous GitHub deployment and skip its open Check Run.
pub async fn supersede_queued<G: GitHubApi>(
    gh: &G,
    store: &Store,
    repo: &str,
    prev_id: u64,
    new_rev: &str,
    now_secs: i64,
) {
    let Ok(Some(mut prev)) = store.run(move |s| s.get_deployment(prev_id)).await else {
        return;
    };
    if !matches!(
        prev.phase,
        DeployPhase::Queued | DeployPhase::WaitingForPeers
    ) || prev.superseded
    {
        return;
    }
    let Some(gh_dep_id) = prev.effective_gh_deployment_id() else {
        if let Err(err) = store
            .run(move |s| s.mark_superseded(prev_id, now_secs))
            .await
        {
            tracing::warn!(prev_id, error = %format!("{err:#}"), "failed to mark uncreated deployment superseded");
        }
        return;
    };
    let label = if new_rev.is_empty() {
        "newer build".to_owned()
    } else {
        new_rev.chars().take(8).collect()
    };
    let desc = format!("Superseded by {label}");
    if let Err(err) = gh
        .create_deployment_status(
            repo,
            gh_dep_id,
            CreateDeploymentStatus {
                state: "inactive",
                description: &desc,
                log_url: prev.non_empty_log_url(),
                environment_url: prev.non_empty_environment_url(),
            },
        )
        .await
    {
        tracing::warn!(gh_dep_id, error = %err, "failed to mark previous deployment inactive");
        return;
    }
    if let Some(check_id) = prev.check_run_id.filter(|_| !prev.check_run_completed) {
        let now_iso = utc_iso(now_secs);
        if let Err(err) = gh
            .update_check_run(
                repo,
                check_id,
                UpdateCheckRun {
                    status: Some("completed"),
                    conclusion: Some("skipped"),
                    details_url: prev.non_empty_log_url(),
                    completed_at: Some(&now_iso),
                    output: Some(crate::format::CheckOutput {
                        title: desc,
                        summary: format!(
                            "Deployment for `{}` was superseded by `{label}` before switching began.",
                            prev.host
                        ),
                        text: None,
                    }),
                },
            )
            .await
        {
            tracing::warn!(check_id, error = %err, "failed to skip superseded check run");
            return;
        }
        prev.check_run_completed = true;
        prev.last_check_key = Some("superseded".to_owned());
        let _ = save_meta(store, &prev).await;
    }
    if let Err(err) = store
        .run(move |s| s.mark_superseded(prev_id, now_secs))
        .await
    {
        tracing::warn!(prev_id, error = %format!("{err:#}"), "failed to persist superseded flag");
    }
}

/// Create the initial GitHub Deployment, `queued` status, and `queued` Check Run.
pub async fn create_queued_on_github<G: GitHubApi>(
    gh: &G,
    store: &Store,
    repo: &str,
    deployment_id: u64,
) {
    let Ok(Some(mut dep)) = store.run(move |s| s.get_deployment(deployment_id)).await else {
        return;
    };
    if dep.gh_deployment_id.is_some()
        || (dep.superseded
            && matches!(
                dep.phase,
                DeployPhase::Queued | DeployPhase::WaitingForPeers
            ))
    {
        return;
    }
    let rev = dep.rev.as_deref().unwrap_or("");
    let dep_ref = if rev.is_empty() { "main" } else { rev };
    let gh_dep_id = match gh
        .create_deployment(
            repo,
            CreateDeployment {
                ref_name: dep_ref,
                environment: &dep.host,
                description: &dep.store_path,
            },
        )
        .await
    {
        Ok(id) => id,
        Err(err) => {
            tracing::warn!(host = %dep.host, deployment_id, error = %err, "failed to create GitHub deployment");
            return;
        }
    };
    dep.gh_deployment_id = Some(gh_dep_id);
    dep.gh_active_deployment_id = Some(gh_dep_id);
    let _ = save_meta(store, &dep).await;

    let desc = format_status_description(&dep);
    if let Err(err) = gh
        .create_deployment_status(
            repo,
            gh_dep_id,
            CreateDeploymentStatus {
                state: "queued",
                description: &desc,
                log_url: dep.non_empty_log_url(),
                environment_url: dep.non_empty_environment_url(),
            },
        )
        .await
    {
        tracing::warn!(host = %dep.host, gh_dep_id, error = %err, "failed to post queued deployment status");
    }

    if is_sha40(rev) {
        let ext_id = deployment_id.to_string();
        let name = format!("deploy/{}", dep.host);
        let started_iso = utc_iso(dep.queued_at);
        match gh
            .create_check_run(
                repo,
                CreateCheckRun {
                    name: &name,
                    head_sha: rev,
                    status: "queued",
                    conclusion: None,
                    details_url: dep.non_empty_log_url(),
                    external_id: Some(&ext_id),
                    started_at: Some(&started_iso),
                    completed_at: None,
                    output: Some(format_queued_check_output(&dep)),
                },
            )
            .await
        {
            Ok(check_id) => {
                dep.check_run_id = Some(check_id);
                dep.last_check_key = Some("queued".to_owned());
                let _ = save_meta(store, &dep).await;
            }
            Err(err) => {
                tracing::warn!(host = %dep.host, error = %err, "failed to create queued check run");
            }
        }
    }
}

/// Sync a deployment's current phase to GitHub Deployment status (with 422 replacement) and Check Run.
pub async fn sync_deployment_phase<G: GitHubApi>(
    gh: &G,
    store: &Store,
    cfg: &GitHubSyncConfig,
    fps: &Mutex<BTreeMap<u64, String>>,
    deployment_id: u64,
    now_secs: i64,
) {
    let Ok(Some(mut dep)) = store.run(move |s| s.get_deployment(deployment_id)).await else {
        return;
    };
    if dep.phase == DeployPhase::Queued
        && (dep.gh_deployment_id.is_none() || dep.is_timed_out() || dep.superseded)
    {
        return;
    }
    let fp = deployment_fingerprint(&dep);
    if fps.lock().await.get(&deployment_id) == Some(&fp) {
        return;
    }
    if dep.gh_deployment_id.is_none() {
        create_queued_on_github(gh, store, &cfg.repo, deployment_id).await;
        if let Ok(Some(reloaded)) = store.run(move |s| s.get_deployment(deployment_id)).await {
            dep = reloaded;
        }
    }
    let Some(mut active_gh_id) = dep.effective_gh_deployment_id() else {
        return;
    };

    let gh_state = dep.phase.github_state();
    let desc = format_status_description(&dep);
    let priv_log = switch_log_url(cfg, &dep);
    let effective_log = priv_log
        .clone()
        .or_else(|| dep.non_empty_log_url().map(str::to_owned));
    let mut dirty = false;

    let status_ok = sync_gh_status(
        gh,
        store,
        &cfg.repo,
        &mut dep,
        &mut active_gh_id,
        gh_state,
        &desc,
        effective_log.as_deref(),
        &mut dirty,
    )
    .await;

    let mut check_ok = true;
    let mut clear_resumed = false;
    if dep.rev.as_deref().is_some_and(is_sha40) {
        check_ok = sync_gh_check(
            gh,
            &cfg.repo,
            &mut dep,
            active_gh_id,
            effective_log.as_deref(),
            priv_log.as_deref(),
            now_secs,
            &mut dirty,
            &mut clear_resumed,
        )
        .await;
    } else if dep.is_resumed_from_timeout() && status_ok {
        clear_resumed = true;
    }

    let saved_ok = !dirty || save_meta(store, &dep).await.is_ok();
    let cleared_ok = !clear_resumed
        || store
            .run(move |s| s.clear_resumed_from_timeout(deployment_id))
            .await
            .inspect_err(|err| {
                tracing::warn!(deployment_id, error = %format!("{err:#}"), "failed to clear resumed_from_timeout");
            })
            .is_ok();
    if status_ok && check_ok && saved_ok && cleared_ok {
        insert_fingerprint(fps, deployment_id, fp).await;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal GitHub status helper mirrors deployment reconciliation state"
)]
async fn sync_gh_status<G: GitHubApi>(
    gh: &G,
    store: &Store,
    repo: &str,
    dep: &mut DeploymentRecord,
    active_gh_id: &mut u64,
    gh_state: &str,
    desc: &str,
    log_url: Option<&str>,
    dirty: &mut bool,
) -> bool {
    let Ok((last_state, last_desc)) = gh.get_latest_deployment_status(repo, *active_gh_id).await
    else {
        return false;
    };
    if last_state.as_deref() == Some(gh_state) && last_desc.as_deref() == Some(desc) {
        return true;
    }
    let env_url = dep.non_empty_environment_url().map(str::to_owned);
    let req = || CreateDeploymentStatus {
        state: gh_state,
        description: desc,
        log_url,
        environment_url: env_url.as_deref(),
    };
    let Err(err) = gh
        .create_deployment_status(repo, *active_gh_id, req())
        .await
    else {
        return true;
    };
    if !err.is_status(422) || !dep.rev.as_deref().is_some_and(is_sha40) {
        tracing::warn!(active_gh_id = *active_gh_id, error = %err, "failed to update GitHub deployment status");
        return false;
    }
    let fresh_state = gh
        .get_latest_deployment_status(repo, *active_gh_id)
        .await
        .ok()
        .and_then(|(s, _)| s);
    if fresh_state.as_deref() != Some("inactive") {
        tracing::warn!(
            active_gh_id = *active_gh_id,
            fresh_state = ?fresh_state,
            error = %err,
            "GitHub returned 422 but deployment is not inactive"
        );
        return false;
    }
    let rev = dep.rev.as_deref().unwrap_or("");
    let Ok(new_id) = gh
        .create_deployment(
            repo,
            CreateDeployment {
                ref_name: rev,
                environment: &dep.host,
                description: &dep.store_path,
            },
        )
        .await
    else {
        return false;
    };
    *active_gh_id = new_id;
    dep.gh_active_deployment_id = Some(new_id);
    *dirty = true;
    let _ = save_meta(store, dep).await;
    gh.create_deployment_status(repo, new_id, req())
        .await
        .is_ok()
}

fn check_run_key(dep: &DeploymentRecord) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}:{}",
        dep.phase.github_state(),
        dep.phase,
        dep.finished_at.unwrap_or(0),
        diff_hash(dep.diff.as_deref()),
        u8::from(dep.stale_notified),
        u8::from(dep.quarantined),
        diff_hash(dep.peer_hold_reason.as_deref()),
        recovery_summary_hash(dep.recovery_summary.as_deref()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal GitHub check-run helper mirrors deployment reconciliation state"
)]
async fn sync_gh_check<G: GitHubApi>(
    gh: &G,
    repo: &str,
    dep: &mut DeploymentRecord,
    active_gh_id: u64,
    effective_log: Option<&str>,
    priv_log: Option<&str>,
    now_secs: i64,
    dirty: &mut bool,
    clear_resumed: &mut bool,
) -> bool {
    let check_key = check_run_key(dep);
    if dep.last_check_key.as_deref() == Some(check_key.as_str()) {
        return true;
    }
    let now_iso = utc_iso(now_secs);
    let output = if dep.phase == DeployPhase::Queued {
        format_queued_check_output(dep)
    } else {
        format_check_output(dep, dep.is_resumed_from_timeout(), priv_log)
    };
    let (status, conclusion, completed_at) = match dep.phase.github_state() {
        "queued" => ("queued", None, None),
        "in_progress" => ("in_progress", None, None),
        "success" => ("completed", Some("success"), Some(now_iso.as_str())),
        _ => ("completed", Some("failure"), Some(now_iso.as_str())),
    };
    let res = if let Some(check_id) = dep.check_run_id.filter(|_| !dep.check_run_completed) {
        gh.update_check_run(
            repo,
            check_id,
            UpdateCheckRun {
                status: Some(status),
                conclusion,
                details_url: effective_log,
                completed_at,
                output: Some(output),
            },
        )
        .await
        .map(|_| {
            if status == "completed" {
                dep.check_run_completed = true;
            }
        })
    } else {
        let rev = dep.rev.as_deref().unwrap_or("");
        let name = format!("deploy/{}", dep.host);
        let ext_id = active_gh_id.to_string();
        let started_iso = dep.started_at.map(utc_iso);
        gh.create_check_run(
            repo,
            CreateCheckRun {
                name: &name,
                head_sha: rev,
                status,
                conclusion,
                details_url: effective_log,
                external_id: Some(&ext_id),
                started_at: Some(started_iso.as_deref().unwrap_or(&now_iso)),
                completed_at,
                output: Some(output),
            },
        )
        .await
        .map(|id| {
            dep.check_run_id = Some(id);
            dep.check_run_completed = status == "completed";
        })
    };
    match res {
        Ok(()) => {
            dep.last_check_key = Some(check_key);
            if dep.is_resumed_from_timeout() {
                dep.timeout = TimeoutState::None;
                *clear_resumed = true;
            }
            *dirty = true;
            true
        }
        Err(err) => {
            tracing::warn!(host = %dep.host, error = %err, "failed to sync GitHub check run");
            false
        }
    }
}

/// Mark a stale queued deployment inactive on GitHub after offline timeout.
pub async fn timeout_deployment<G: GitHubApi>(
    gh: &G,
    store: &Store,
    cfg: &GitHubSyncConfig,
    deployment_id: u64,
    now_secs: i64,
) {
    let Ok(Some(mut dep)) = store.run(move |s| s.get_deployment(deployment_id)).await else {
        return;
    };
    if !matches!(
        dep.phase,
        DeployPhase::Queued | DeployPhase::WaitingForPeers
    ) || dep.is_timed_out()
        || dep.superseded
    {
        return;
    }
    let Some(gh_id) = dep.effective_gh_deployment_id() else {
        let _ = store
            .run(move |s| s.mark_timed_out(deployment_id, now_secs))
            .await;
        return;
    };
    let Ok((last_state, _)) = gh.get_latest_deployment_status(&cfg.repo, gh_id).await else {
        return;
    };
    let can_timeout = matches!(last_state.as_deref(), Some("queued" | "inactive") | None)
        || (dep.phase == DeployPhase::WaitingForPeers
            && last_state.as_deref() == Some("in_progress"));
    if !can_timeout {
        return;
    }
    let desc = format!("Timed out waiting for {} (offline/asleep)", dep.host);
    if last_state.as_deref() != Some("inactive")
        && let Err(err) = gh
            .create_deployment_status(
                &cfg.repo,
                gh_id,
                CreateDeploymentStatus {
                    state: "inactive",
                    description: &desc,
                    log_url: dep.non_empty_log_url(),
                    environment_url: dep.non_empty_environment_url(),
                },
            )
            .await
    {
        tracing::warn!(host = %dep.host, gh_id, error = %err, "failed to mark timed-out deployment inactive");
        return;
    }
    if let Some(check_id) = dep.check_run_id.filter(|_| !dep.check_run_completed) {
        let minutes = (cfg.queued_timeout_secs / 60).max(1);
        let now_iso = utc_iso(now_secs);
        if let Err(err) = gh
            .update_check_run(
                &cfg.repo,
                check_id,
                UpdateCheckRun {
                    status: Some("completed"),
                    conclusion: Some("skipped"),
                    details_url: dep.non_empty_log_url(),
                    completed_at: Some(&now_iso),
                    output: Some(crate::format::CheckOutput {
                        title: format!("Timed out waiting for {} (offline)", dep.host),
                        summary: format!(
                            "Waited {minutes}m for `{}` to pick up `{}`.\n\nIt will automatically report status when `{}` reconnects.",
                            dep.host, dep.store_path, dep.host
                        ),
                        text: None,
                    }),
                },
            )
            .await
        {
            tracing::warn!(host = %dep.host, check_id, error = %err, "failed to skip timed-out check run");
            return;
        }
        dep.check_run_completed = true;
        dep.last_check_key = Some("timed_out".to_owned());
    }
    let check_run_completed = dep.check_run_completed;
    let last_check_key = dep.last_check_key.clone();
    match store
        .run(move |s| {
            s.record_timeout_result(
                deployment_id,
                check_run_completed,
                last_check_key.as_deref(),
                true,
                now_secs,
            )
        })
        .await
    {
        Ok(true) => {
            tracing::info!(host = %dep.host, deployment_id, "marked queued deployment inactive after timeout");
        }
        Ok(false) => {
            tracing::debug!(host = %dep.host, deployment_id, "skipped marking timeout because deployment left queued");
        }
        Err(err) => {
            tracing::warn!(host = %dep.host, deployment_id, error = %format!("{err:#}"), "failed to persist timeout state");
        }
    }
}

/// Alert on GitHub when a host remains in `restoring_state` beyond the staleness threshold.
///
/// Marks `stale_notified` strictly after GitHub API updates succeed.
pub async fn notify_stale_restoring_on_github<G: GitHubApi>(
    gh: &G,
    store: &Store,
    cfg: &GitHubSyncConfig,
    deployment_id: u64,
    now_secs: i64,
) {
    let Ok(Some(mut dep)) = store.run(move |s| s.get_deployment(deployment_id)).await else {
        return;
    };
    if dep.phase != DeployPhase::RestoringState || dep.stale_notified || dep.superseded {
        return;
    }
    let mut stale_dep = dep.clone();
    stale_dep.stale_notified = true;
    let desc = format_status_description(&stale_dep);
    let priv_log = switch_log_url(cfg, &stale_dep);
    let effective_log = priv_log
        .clone()
        .or_else(|| stale_dep.non_empty_log_url().map(str::to_owned));
    let mut any_ok = false;
    let mut any_err = false;

    if let Some(gh_id) = stale_dep.effective_gh_deployment_id() {
        match gh
            .create_deployment_status(
                &cfg.repo,
                gh_id,
                CreateDeploymentStatus {
                    state: "in_progress",
                    description: &desc,
                    log_url: effective_log.as_deref(),
                    environment_url: stale_dep.non_empty_environment_url(),
                },
            )
            .await
        {
            Ok(_) => any_ok = true,
            Err(err) => {
                any_err = true;
                tracing::warn!(host = %dep.host, gh_id, error = %err, "failed to post stale restoring_state status");
            }
        }
    }

    if let Some(check_id) = dep.check_run_id.filter(|_| !dep.check_run_completed) {
        let output = format_check_output(
            &stale_dep,
            stale_dep.is_resumed_from_timeout(),
            priv_log.as_deref(),
        );
        match gh
            .update_check_run(
                &cfg.repo,
                check_id,
                UpdateCheckRun {
                    status: Some("in_progress"),
                    conclusion: None,
                    details_url: effective_log.as_deref(),
                    completed_at: None,
                    output: Some(output),
                },
            )
            .await
        {
            Ok(_) => {
                dep.last_check_key = Some(check_run_key(&stale_dep));
                let _ = save_meta(store, &dep).await;
                any_ok = true;
            }
            Err(err) => {
                any_err = true;
                tracing::warn!(host = %dep.host, check_id, error = %err, "failed to update stale restoring_state check run");
            }
        }
    }

    if any_ok && !any_err {
        match store
            .run(move |s| s.mark_stale_notified(deployment_id, now_secs))
            .await
        {
            Ok(true) => {
                tracing::warn!(host = %dep.host, deployment_id, "notified GitHub of stale restoring_state deployment");
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(host = %dep.host, deployment_id, error = %format!("{err:#}"), "failed to persist stale_notified flag");
            }
        }
    }
}
