//! NATS `status/*` watcher, GitHub deployment/check sync, and queued timeout sweeper.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::format::{
    TIMEOUT_CHECK_INTERVAL_SECONDS, current_epoch_secs, format_check_output,
    format_status_description, is_sha40, non_empty, parse_status_line, truncate_description,
    utc_now_iso,
};
use crate::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, UpdateCheckRun,
};
use crate::log_server::{LogServerError, start_log_server};
use crate::models::{
    ActionableState, Bucket, CheckOutput, CheckRunConclusion, CheckRunStatus, DeployLog,
    DeployMeta, DeployPhase, DeploymentState, LogFingerprint, StatusUpdate,
};
use crate::nats::{NatsError, NatsKvClient, NatsStore, get_json, put_json, status_line_from_entry};

/// Deduplication snapshot stored per deployment ID in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedState {
    pub state: ActionableState,
    pub phase: Option<DeployPhase>,
    pub log_fingerprint: Option<LogFingerprint>,
}

/// In-memory deduplication map: `deployment_id -> ReportedState`.
pub type ReportedMap = HashMap<u64, ReportedState>;

/// Runtime configuration for the `status` daemon.
#[derive(Debug, Clone)]
pub struct StatusConfig {
    pub repo: String,
    pub hydra_url: String,
    pub queued_timeout: u64,
    pub deploy_logs_url: Option<String>,
    pub log_server_listen: Option<String>,
}

struct StatusEvent<'a> {
    state: ActionableState,
    phase: Option<&'a DeployPhase>,
    host: Option<&'a str>,
    store_path: &'a str,
    description: &'a str,
    effective_log_url: Option<&'a str>,
    env_url: Option<&'a str>,
    switch_log_url: Option<&'a str>,
    log_data: Option<&'a DeployLog>,
    was_timed_out: bool,
}

struct DeploySyncResult {
    ok: bool,
    active_dep_id: u64,
    replaced: bool,
}

enum CheckSyncOutcome {
    Unchanged,
    Updated,
    Failed,
}

/// Stateful processor syncing NATS deploy status updates and timeouts to GitHub.
pub struct StatusProcessor<'a, G, S> {
    cfg: &'a StatusConfig,
    gh: &'a G,
    nats: &'a S,
    pub reported: ReportedMap,
    now_fn: fn() -> i64,
}

impl<'a, G: GitHubApi, S: NatsStore> StatusProcessor<'a, G, S> {
    /// Construct a new status processor using the system UTC clock.
    #[must_use]
    pub fn new(cfg: &'a StatusConfig, gh: &'a G, nats: &'a S) -> Self {
        Self {
            cfg,
            gh,
            nats,
            reported: HashMap::new(),
            now_fn: current_epoch_secs,
        }
    }

    /// Override the clock source (useful in tests).
    #[must_use]
    pub const fn with_clock(mut self, now_fn: fn() -> i64) -> Self {
        self.now_fn = now_fn;
        self
    }

    async fn persist_meta(&self, meta: &DeployMeta, orig_deployment_id: u64) {
        if let Err(err) = put_json(
            self.nats,
            Bucket::DeployMeta,
            &format!("dep_{orig_deployment_id}"),
            meta,
        )
        .await
        {
            warn!(deployment_id = orig_deployment_id, error = %err, "failed to persist dep metadata");
        }
        if let Some(host) = non_empty(meta.host.as_deref()) {
            let host_key = format!("host_{host}");
            let current: Option<DeployMeta> =
                get_json(self.nats, Bucket::DeployMeta, &host_key).await;
            if (current.is_none()
                || current.as_ref().and_then(|c| c.deployment_id) == Some(orig_deployment_id))
                && let Err(err) = put_json(self.nats, Bucket::DeployMeta, &host_key, meta).await
            {
                warn!(host, deployment_id = orig_deployment_id, error = %err, "failed to persist host metadata");
            }
        }
    }

    async fn replace_inactive_deployment(
        &self,
        active_dep_id: u64,
        host: &str,
        rev: &str,
        dep_desc: &str,
        status_req: CreateDeploymentStatus<'_>,
    ) -> DeploySyncResult {
        let new_dep_id = match self
            .gh
            .create_deployment(
                &self.cfg.repo,
                CreateDeployment {
                    ref_name: rev,
                    environment: host,
                    description: dep_desc,
                },
            )
            .await
        {
            Ok(id) => id,
            Err(err) => {
                warn!(deployment_id = active_dep_id, error = %err, "failed to create replacement deployment");
                return DeploySyncResult {
                    ok: false,
                    active_dep_id,
                    replaced: false,
                };
            }
        };
        info!(
            host,
            old_deployment_id = active_dep_id,
            new_deployment_id = new_dep_id,
            "created replacement deployment for inactive deployment"
        );
        let ok = match self
            .gh
            .create_deployment_status(&self.cfg.repo, new_dep_id, status_req)
            .await
        {
            Ok(()) => true,
            Err(err) => {
                warn!(deployment_id = new_dep_id, error = %err, "failed to update replacement deployment status");
                false
            }
        };
        DeploySyncResult {
            ok,
            active_dep_id: new_dep_id,
            replaced: true,
        }
    }

    async fn sync_deployment_status(
        &self,
        ev: &StatusEvent<'_>,
        meta: Option<&DeployMeta>,
        active_dep_id: u64,
    ) -> DeploySyncResult {
        let failed = || DeploySyncResult {
            ok: false,
            active_dep_id,
            replaced: false,
        };
        let state = ev.state.deployment_state();
        let (last_state, last_desc) = match self
            .gh
            .get_latest_deployment_status(&self.cfg.repo, active_dep_id)
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                warn!(deployment_id = active_dep_id, error = %err, "failed to inspect deployment status");
                return failed();
            }
        };
        if last_state == Some(state) && last_desc.as_deref() == Some(ev.description) {
            return DeploySyncResult {
                ok: true,
                active_dep_id,
                replaced: false,
            };
        }

        let status_req = CreateDeploymentStatus {
            state,
            description: ev.description,
            log_url: ev.effective_log_url,
            environment_url: ev.env_url,
            auto_inactive: None,
        };
        let Err(err) = self
            .gh
            .create_deployment_status(&self.cfg.repo, active_dep_id, status_req.clone())
            .await
        else {
            return DeploySyncResult {
                ok: true,
                active_dep_id,
                replaced: false,
            };
        };

        let rev = meta.and_then(|m| m.rev.as_deref());
        if err.is_status(422)
            && last_state == Some(DeploymentState::Inactive)
            && let (Some(target_host), Some(rev)) = (ev.host, rev.filter(|r| is_sha40(r)))
        {
            let dep_desc = meta
                .and_then(|m| non_empty(m.store_path.as_deref()))
                .unwrap_or(ev.store_path);
            return self
                .replace_inactive_deployment(active_dep_id, target_host, rev, dep_desc, status_req)
                .await;
        }
        warn!(deployment_id = active_dep_id, error = %err, "failed to update deployment status");
        failed()
    }

    async fn sync_check_run(
        &self,
        meta: &mut DeployMeta,
        host: &str,
        ev: &StatusEvent<'_>,
        active_dep_id: u64,
    ) -> CheckSyncOutcome {
        let finished_str = ev
            .log_data
            .and_then(|d| d.finished_at)
            .map_or_else(String::new, |t| t.to_string());
        let check_key = format!(
            "{}:{}:{finished_str}",
            ev.state,
            ev.phase.map_or("", DeployPhase::as_str)
        );
        if meta.last_check_key.as_deref() == Some(check_key.as_str()) {
            return CheckSyncOutcome::Unchanged;
        }

        let now_iso = utc_now_iso((self.now_fn)());
        let output = format_check_output(
            meta,
            ev.state,
            ev.log_data,
            ev.was_timed_out,
            ev.switch_log_url,
        );
        let check_status = ev.state.check_status();
        let conclusion = ev.state.check_conclusion();
        let completed_at = (check_status == CheckRunStatus::Completed).then_some(now_iso.as_str());

        let check_res =
            if let Some(check_id) = meta.check_run_id.filter(|_| !meta.check_run_completed) {
                self.gh
                    .update_check_run(
                        &self.cfg.repo,
                        check_id,
                        UpdateCheckRun {
                            status: Some(check_status),
                            conclusion,
                            details_url: ev.effective_log_url,
                            completed_at,
                            output: Some(output),
                        },
                    )
                    .await
                    .map(|()| {
                        if check_status == CheckRunStatus::Completed {
                            meta.check_run_completed = true;
                        }
                    })
            } else {
                let rev = meta.rev.as_deref().unwrap_or("");
                let check_name = format!("deploy/{host}");
                let ext_id = active_dep_id.to_string();
                let started_opt = ev.log_data.and_then(|d| d.started_at).map(utc_now_iso);
                self.gh
                    .create_check_run(
                        &self.cfg.repo,
                        CreateCheckRun {
                            name: &check_name,
                            head_sha: rev,
                            status: check_status,
                            conclusion,
                            details_url: ev.effective_log_url,
                            external_id: Some(&ext_id),
                            started_at: Some(started_opt.as_deref().unwrap_or(&now_iso)),
                            completed_at,
                            output: Some(output),
                        },
                    )
                    .await
                    .map(|new_check_id| {
                        meta.check_run_id = Some(new_check_id);
                        meta.check_run_completed = check_status == CheckRunStatus::Completed;
                    })
            };

        match check_res {
            Ok(()) => {
                meta.last_check_key = Some(check_key);
                meta.timed_out = false;
                CheckSyncOutcome::Updated
            }
            Err(err) => {
                warn!(host, deployment_id = active_dep_id, error = %err, "failed to sync check run");
                CheckSyncOutcome::Failed
            }
        }
    }

    /// Process one NATS `status/<host>` update. Returns `true` if handled without error.
    pub async fn handle_status_line(&mut self, line: &str) -> bool {
        let Some((deployment_id, store_path, build_id, state)) = parse_actionable_status(line)
        else {
            return true;
        };
        let mut meta: Option<DeployMeta> = get_json(
            self.nats,
            Bucket::DeployMeta,
            &format!("dep_{deployment_id}"),
        )
        .await;
        let host = meta
            .as_ref()
            .and_then(|m| non_empty(m.host.as_deref()))
            .map(str::to_owned);
        let log_data: Option<DeployLog> = match host.as_deref() {
            Some(h) => {
                get_json(
                    self.nats,
                    Bucket::DeployLogs,
                    &format!("{h}_{deployment_id}"),
                )
                .await
            }
            None => None,
        };
        let phase = log_data.as_ref().and_then(|d| d.phase.as_ref());
        let dedup_key = ReportedState {
            state,
            phase: phase.cloned(),
            log_fingerprint: log_data.as_ref().map(DeployLog::fingerprint),
        };
        if self.reported.get(&deployment_id) == Some(&dedup_key) {
            return true;
        }

        let description = format_status_description(
            state.deployment_state(),
            phase,
            host.as_deref(),
            &store_path,
            log_data.as_ref().and_then(DeployLog::duration_seconds),
        );
        let (log_url, env_url, switch_log_url) = resolve_status_urls(
            meta.as_ref(),
            build_id,
            &self.cfg.hydra_url,
            self.cfg.deploy_logs_url.as_deref(),
            host.as_deref(),
            deployment_id,
            log_data.is_some(),
        );
        let ev = StatusEvent {
            state,
            phase,
            host: host.as_deref(),
            store_path: &store_path,
            description: &description,
            effective_log_url: switch_log_url.as_deref().or(log_url.as_deref()),
            env_url: env_url.as_deref(),
            switch_log_url: switch_log_url.as_deref(),
            log_data: log_data.as_ref(),
            was_timed_out: meta.as_ref().is_some_and(|m| m.timed_out),
        };
        let initial_dep_id = meta
            .as_ref()
            .map_or(deployment_id, |m| m.effective_deployment_id(deployment_id));
        let deploy_sync = self
            .sync_deployment_status(&ev, meta.as_ref(), initial_dep_id)
            .await;

        let mut ok = deploy_sync.ok;
        if let Some(m) = meta.as_mut() {
            let mut dirty = deploy_sync.replaced;
            if dirty {
                m.active_deployment_id = Some(deploy_sync.active_dep_id);
            }
            if let Some(h) = ev.host.filter(|_| m.rev.as_deref().is_some_and(is_sha40)) {
                match self
                    .sync_check_run(m, h, &ev, deploy_sync.active_dep_id)
                    .await
                {
                    CheckSyncOutcome::Unchanged => {}
                    CheckSyncOutcome::Updated => dirty = true,
                    CheckSyncOutcome::Failed => ok = false,
                }
            } else if ev.was_timed_out {
                m.timed_out = false;
                dirty = true;
            }
            if dirty {
                self.persist_meta(m, deployment_id).await;
            }
        }
        if ok {
            self.reported.insert(deployment_id, dedup_key);
        }
        ok
    }

    async fn mark_deployment_timed_out(
        &mut self,
        meta: &mut DeployMeta,
        deployment_id: u64,
        active_dep_id: u64,
        last_state: Option<DeploymentState>,
        now_secs: i64,
    ) -> bool {
        let host = meta.host.as_deref().unwrap_or("");
        let store_path = meta.store_path.as_deref().unwrap_or("");
        let timeout_desc = format!("Timed out waiting for {host} (offline/asleep)");
        let mut ok = if matches!(last_state, Some(DeploymentState::Queued) | None)
            && let Err(err) = self
                .gh
                .create_deployment_status(
                    &self.cfg.repo,
                    active_dep_id,
                    CreateDeploymentStatus {
                        state: DeploymentState::Inactive,
                        description: &timeout_desc,
                        log_url: non_empty(meta.log_url.as_deref()),
                        environment_url: non_empty(meta.environment_url.as_deref()),
                        auto_inactive: None,
                    },
                )
                .await
        {
            warn!(host, deployment_id = active_dep_id, error = %err, "failed to mark deployment inactive on timeout");
            false
        } else {
            true
        };

        if let Some(check_id) = meta.check_run_id.filter(|_| !meta.check_run_completed) {
            let minutes = (self.cfg.queued_timeout / 60).max(1);
            let completed_at = utc_now_iso(now_secs);
            match self
                .gh
                .update_check_run(
                    &self.cfg.repo,
                    check_id,
                    UpdateCheckRun {
                        status: Some(CheckRunStatus::Completed),
                        conclusion: Some(CheckRunConclusion::Skipped),
                        details_url: non_empty(meta.log_url.as_deref()),
                        completed_at: Some(&completed_at),
                        output: Some(CheckOutput {
                            title: truncate_description(
                                &format!("Timed out waiting for {host} (offline)"),
                                140,
                            ),
                            summary: format!(
                                "Waited {minutes}m for `{host}` to pick up `{store_path}`.\n\nThis deployment will automatically report status and update checks when `{host}` resumes and switches."
                            ),
                            text: None,
                        }),
                    },
                )
                .await
            {
                Ok(()) => {
                    meta.check_run_completed = true;
                    meta.last_check_key = Some("timed_out".to_owned());
                }
                Err(err) => {
                    warn!(host, check_run_id = check_id, error = %err, "failed to skip check run on timeout");
                    ok = false;
                }
            }
        }

        if ok {
            meta.timed_out = true;
            self.persist_meta(meta, deployment_id).await;
            self.reported.remove(&deployment_id);
            info!(
                host = meta.host.as_deref().unwrap_or(""),
                deployment_id = active_dep_id,
                "marked deployment inactive after offline timeout"
            );
        }
        ok
    }

    /// Mark stale queued deployments inactive after `queued_timeout` seconds.
    pub async fn check_queued_timeouts(&mut self) -> usize {
        let now_secs = (self.now_fn)();
        let keys = match self.nats.list_host_meta_keys().await {
            Ok(keys) => keys,
            Err(err) => {
                warn!(error = %err, "failed to list host metadata keys during timeout sweep");
                return 0;
            }
        };
        let mut timed_out_count = 0;

        for key in keys {
            let Some(mut meta) =
                get_json::<S, DeployMeta>(self.nats, Bucket::DeployMeta, &key).await
            else {
                continue;
            };
            if meta.timed_out {
                continue;
            }
            let (Some(host), Some(store_path), Some(deployment_id), Some(queued_at)) = (
                meta.host.as_deref(),
                meta.store_path.as_deref(),
                meta.deployment_id,
                meta.queued_at,
            ) else {
                continue;
            };
            if now_secs < queued_at.saturating_add_unsigned(self.cfg.queued_timeout) {
                continue;
            }

            let status_raw = match self.nats.get(Bucket::Status, host).await {
                Ok(val) => val,
                Err(err) => {
                    warn!(host, error = %err, "failed to read current host status during timeout sweep");
                    continue;
                }
            };
            if status_matches_deploy(status_raw.as_deref(), store_path, deployment_id) {
                continue;
            }

            let active_dep_id = meta.effective_deployment_id(deployment_id);
            let last_state = match self
                .gh
                .get_latest_deployment_status(&self.cfg.repo, active_dep_id)
                .await
            {
                Ok((state, _)) => state,
                Err(err) => {
                    warn!(deployment_id = active_dep_id, error = %err, "failed to check deployment status for timeout");
                    continue;
                }
            };
            if !matches!(
                last_state,
                Some(DeploymentState::Queued | DeploymentState::Inactive) | None
            ) {
                continue;
            }

            if self
                .mark_deployment_timed_out(
                    &mut meta,
                    deployment_id,
                    active_dep_id,
                    last_state,
                    now_secs,
                )
                .await
            {
                timed_out_count += 1;
            }
        }

        timed_out_count
    }
}

fn parse_actionable_status(line: &str) -> Option<(u64, String, Option<u64>, ActionableState)> {
    let StatusUpdate {
        state,
        store_path,
        deployment_id: Some(deployment_id),
        build_id,
    } = parse_status_line(line)?
    else {
        return None;
    };
    let actionable = ActionableState::from_nats_state(&state)?;
    Some((deployment_id, store_path, build_id, actionable))
}

fn resolve_status_urls(
    meta: Option<&DeployMeta>,
    build_id: Option<u64>,
    hydra_url: &str,
    deploy_logs_url: Option<&str>,
    host: Option<&str>,
    deployment_id: u64,
    has_log: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    let build_url = build_id.map(|id| format!("{}/build/{id}", hydra_url.trim_end_matches('/')));
    let log_url = meta
        .and_then(|m| non_empty(m.log_url.as_deref()))
        .map(str::to_owned)
        .or_else(|| build_url.clone());
    let env_url = meta
        .and_then(|m| non_empty(m.environment_url.as_deref()))
        .map(str::to_owned)
        .or_else(|| meta.and(build_url));
    // Use original deployment_id so the URL matches the NATS deploy_logs key
    // even after an HTTP 422 replacement deployment.
    let switch_log_url = match (non_empty(deploy_logs_url), host, has_log) {
        (Some(base), Some(h), true) => Some(format!(
            "{}/{h}/{deployment_id}",
            base.trim_end_matches('/')
        )),
        _ => None,
    };
    (log_url, env_url, switch_log_url)
}

fn status_matches_deploy(status_raw: Option<&str>, store_path: &str, deployment_id: u64) -> bool {
    let Some(raw) = non_empty(status_raw) else {
        return false;
    };
    if let Some(parsed) = parse_status_line(raw) {
        return parsed.store_path == store_path || parsed.deployment_id == Some(deployment_id);
    }
    raw.split_whitespace().nth(1) == Some(store_path)
}

fn spawn_shutdown_signal(
    shutdown: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>, std::io::Error> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        Ok(tokio::spawn(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            shutdown.cancel();
        }))
    }
    #[cfg(not(unix))]
    {
        Ok(tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown.cancel();
        }))
    }
}

/// Subscribe to NATS `status` KV updates, sweep offline timeouts, and optionally serve logs.
///
/// # Errors
/// Returns [`DaemonError`] if initializing buckets, registering shutdown signals, or binding the
/// embedded log server fails.
pub async fn run_status_daemon<G: GitHubApi>(
    cfg: &StatusConfig,
    nats: &NatsKvClient,
    gh: &G,
) -> Result<(), DaemonError> {
    nats.ensure_all_buckets().await?;
    let mut processor = StatusProcessor::new(cfg, gh, nats);

    let shutdown = CancellationToken::new();
    let signal_task = spawn_shutdown_signal(shutdown.clone())?;

    let server_handle = if let Some(listen) = cfg.log_server_listen.as_deref() {
        let server = start_log_server(listen, nats.clone(), shutdown.clone()).await?;
        info!(addr = %server.addr, "listening for private deploy logs");
        Some(server.task)
    } else {
        None
    };

    let mut ticker = tokio::time::interval(Duration::from_secs(TIMEOUT_CHECK_INTERVAL_SECONDS));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    while !shutdown.is_cancelled() {
        let mut watch = match nats.watch_status().await {
            Ok(stream) => stream,
            Err(err) => {
                warn!(error = %err, "failed to watch NATS status bucket");
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };

        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {
                    processor.check_queued_timeouts().await;
                }
                maybe_item = watch.next() => match maybe_item {
                    Some(Ok(entry)) => {
                        if let Some(line) = status_line_from_entry(&entry) {
                            processor.handle_status_line(&line).await;
                        }
                    }
                    Some(Err(err)) => {
                        warn!(error = %err, "NATS status watch error");
                        break;
                    }
                    None => break,
                }
            }
        }

        if !shutdown.is_cancelled() {
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }

    shutdown.cancel();
    signal_task.abort();
    if let Some(task) = server_handle {
        let _ = task.await;
    }
    Ok(())
}

/// Errors emitted when starting the `status` daemon.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Nats(#[from] NatsError),
    #[error(transparent)]
    LogServer(#[from] LogServerError),
    #[error("failed to register shutdown signal handler: {0}")]
    Signal(#[from] std::io::Error),
}
