//! NATS `status/*` watcher, GitHub deployment/check sync, and queued timeout sweeper.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::format::{
    TIMEOUT_CHECK_INTERVAL_SECONDS, current_epoch_secs, format_check_output,
    format_status_description, is_sha40, log_duration_seconds, log_fingerprint, non_empty,
    parse_status_line, truncate_description, utc_now_iso,
};
use crate::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, UpdateCheckRun,
};
use crate::log_server::start_log_server;
use crate::models::{CheckOutput, DeployLog, DeployMeta, StatusUpdate};
use crate::nats::{NatsError, NatsKvClient, NatsStore, get_json, put_json, status_line_from_entry};

/// In-memory deduplication map: `deployment_id -> (gh_state, phase, log_fingerprint)`.
pub type ReportedMap = HashMap<u64, (String, String, String)>;

/// Runtime configuration for the `status` daemon.
#[derive(Debug, Clone)]
pub struct StatusConfig {
    pub repo: String,
    pub hydra_url: String,
    pub queued_timeout: u64,
    pub deploy_logs_url: Option<String>,
    pub log_server_listen: Option<String>,
}

async fn persist_meta<S: NatsStore>(nats: &S, meta: &DeployMeta, orig_deployment_id: u64) {
    let _ = put_json(
        nats,
        "deploy_meta",
        &format!("dep_{orig_deployment_id}"),
        meta,
    )
    .await;
    if let Some(host) = non_empty(meta.host.as_deref()) {
        let host_key = format!("host_{host}");
        let current: Option<DeployMeta> = get_json(nats, "deploy_meta", &host_key).await;
        if current.is_none()
            || current.as_ref().and_then(|c| c.deployment_id) == Some(orig_deployment_id)
        {
            let _ = put_json(nats, "deploy_meta", &host_key, meta).await;
        }
    }
}

struct SyncDeploymentCtx<'a> {
    repo: &'a str,
    gh_state: &'a str,
    description: &'a str,
    effective_log_url: Option<&'a str>,
    env_url: Option<&'a str>,
    host: Option<&'a str>,
    store_path: &'a str,
}

async fn sync_deployment_status<G: GitHubApi>(
    gh: &G,
    ctx: &SyncDeploymentCtx<'_>,
    meta: &mut Option<DeployMeta>,
    active_dep_id: &mut u64,
    meta_dirty: &mut bool,
    log: &(dyn Fn(&str) + Send + Sync),
) -> bool {
    let (last_state, last_desc) = match gh
        .get_latest_deployment_status(ctx.repo, *active_dep_id)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            log(&format!(
                "Warning: failed to update deployment {active_dep_id}: {err}"
            ));
            return false;
        }
    };
    if last_state.as_deref() == Some(ctx.gh_state) && last_desc.as_deref() == Some(ctx.description)
    {
        return true;
    }

    let status_req = || CreateDeploymentStatus {
        state: ctx.gh_state,
        description: ctx.description,
        log_url: ctx.effective_log_url,
        environment_url: ctx.env_url,
        auto_inactive: None,
    };
    let Err(err) = gh
        .create_deployment_status(ctx.repo, *active_dep_id, status_req())
        .await
    else {
        return true;
    };

    let can_replace = err.is_status(422)
        && last_state.as_deref() == Some("inactive")
        && ctx.host.is_some()
        && meta
            .as_ref()
            .and_then(|m| m.rev.as_deref())
            .is_some_and(is_sha40);
    if !can_replace {
        log(&format!(
            "Warning: failed to update deployment {active_dep_id}: {err}"
        ));
        return false;
    }

    let h = ctx.host.unwrap_or("");
    let rev = meta.as_ref().and_then(|m| m.rev.as_deref()).unwrap_or("");
    let dep_desc =
        non_empty(meta.as_ref().and_then(|m| m.store_path.as_deref())).unwrap_or(ctx.store_path);
    let new_dep_id = match gh
        .create_deployment(
            ctx.repo,
            CreateDeployment {
                ref_name: rev,
                environment: h,
                description: dep_desc,
            },
        )
        .await
    {
        Ok(id) => id,
        Err(err2) => {
            log(&format!(
                "Warning: failed to update deployment {active_dep_id}: {err2}"
            ));
            return false;
        }
    };
    log(&format!(
        "Created replacement deployment {new_dep_id} for inactive deployment {active_dep_id} on {h}"
    ));
    *active_dep_id = new_dep_id;
    if let Some(m) = meta.as_mut() {
        m.active_deployment_id = Some(new_dep_id);
        *meta_dirty = true;
    }
    if let Err(err2) = gh
        .create_deployment_status(ctx.repo, new_dep_id, status_req())
        .await
    {
        log(&format!(
            "Warning: failed to update deployment {new_dep_id}: {err2}"
        ));
        return false;
    }
    true
}

struct CheckSyncCtx<'a> {
    repo: &'a str,
    host: &'a str,
    gh_state: &'a str,
    phase: Option<&'a str>,
    active_dep_id: u64,
    log_data: Option<&'a DeployLog>,
    effective_log_url: Option<&'a str>,
    switch_log_url: Option<&'a str>,
    was_timed_out: bool,
}

#[allow(clippy::cast_possible_truncation)]
async fn sync_check_run<G: GitHubApi>(
    gh: &G,
    m: &mut DeployMeta,
    ctx: &CheckSyncCtx<'_>,
    now_fn: &(dyn Fn() -> f64 + Send + Sync),
    log: &(dyn Fn(&str) + Send + Sync),
) -> Result<bool, ()> {
    let finished_str = ctx
        .log_data
        .and_then(|d| d.finished_at)
        .map_or_else(String::new, |t| t.to_string());
    let check_key = format!(
        "{}:{}:{finished_str}",
        ctx.gh_state,
        ctx.phase.unwrap_or("")
    );
    if m.last_check_key.as_deref() == Some(check_key.as_str()) {
        return Ok(false);
    }

    let now_iso = utc_now_iso(now_fn() as i64);
    let output = format_check_output(
        m,
        ctx.gh_state,
        ctx.log_data,
        ctx.was_timed_out,
        ctx.switch_log_url,
    );
    let (check_status, conclusion, completed_at) = match ctx.gh_state {
        "in_progress" => ("in_progress", None, None),
        "success" => ("completed", Some("success"), Some(now_iso.as_str())),
        _ => ("completed", Some("failure"), Some(now_iso.as_str())),
    };

    let check_res = if let Some(check_id) = m.check_run_id.filter(|_| !m.check_run_completed) {
        gh.update_check_run(
            ctx.repo,
            check_id,
            UpdateCheckRun {
                status: Some(check_status),
                conclusion,
                details_url: ctx.effective_log_url,
                completed_at,
                output: Some(output),
            },
        )
        .await
        .map(|_| {
            if check_status == "completed" {
                m.check_run_completed = true;
            }
        })
    } else {
        let rev = m.rev.as_deref().unwrap_or("");
        let check_name = format!("deploy/{}", ctx.host);
        let ext_id = ctx.active_dep_id.to_string();
        let started_opt = ctx.log_data.and_then(|d| d.started_at).map(utc_now_iso);
        gh.create_check_run(
            ctx.repo,
            CreateCheckRun {
                name: &check_name,
                head_sha: rev,
                status: check_status,
                conclusion,
                details_url: ctx.effective_log_url,
                external_id: Some(&ext_id),
                started_at: Some(started_opt.as_deref().unwrap_or(&now_iso)),
                completed_at,
                output: Some(output),
            },
        )
        .await
        .map(|new_check_id| {
            m.check_run_id = Some(new_check_id);
            m.check_run_completed = check_status == "completed";
        })
    };

    match check_res {
        Ok(()) => {
            m.last_check_key = Some(check_key);
            m.timed_out = false;
            Ok(true)
        }
        Err(err) => {
            log(&format!(
                "Warning: failed to update check run for {} (dep {}): {err}",
                ctx.host, ctx.active_dep_id
            ));
            Err(())
        }
    }
}

fn parse_actionable_status(line: &str) -> Option<(u64, String, Option<u64>, &'static str)> {
    let StatusUpdate {
        state,
        store_path,
        deployment_id: Some(deployment_id),
        build_id,
    } = parse_status_line(line)?
    else {
        return None;
    };
    let gh_state = match state.as_str() {
        "in_progress" => "in_progress",
        "succeeded" => "success",
        "failed" => "failure",
        _ => return None,
    };
    Some((deployment_id, store_path, build_id, gh_state))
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
        .and_then(DeployMeta::non_empty_log_url)
        .map(str::to_owned)
        .or_else(|| build_url.clone());
    let env_url = meta
        .and_then(DeployMeta::non_empty_environment_url)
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

/// Process one NATS `status/<host>` update. Returns `true` if handled without error.
#[allow(clippy::too_many_arguments)]
pub async fn handle_status_line<G: GitHubApi, S: NatsStore>(
    line: &str,
    gh: &G,
    nats: &S,
    repo: &str,
    hydra_url: &str,
    reported: &mut ReportedMap,
    deploy_logs_url: Option<&str>,
    now_fn: &(dyn Fn() -> f64 + Send + Sync),
    log: &(dyn Fn(&str) + Send + Sync),
) -> bool {
    let Some((deployment_id, store_path, build_id, gh_state)) = parse_actionable_status(line)
    else {
        return true;
    };
    let mut meta: Option<DeployMeta> =
        get_json(nats, "deploy_meta", &format!("dep_{deployment_id}")).await;
    let host = meta
        .as_ref()
        .and_then(|m| non_empty(m.host.as_deref()))
        .map(str::to_owned);
    let log_data: Option<DeployLog> = match host.as_deref() {
        Some(h) => get_json(nats, "deploy_logs", &format!("{h}_{deployment_id}")).await,
        None => None,
    };
    let phase = log_data
        .as_ref()
        .and_then(|d| non_empty(d.phase.as_deref()));
    let dedup_key = (
        gh_state.to_owned(),
        phase.unwrap_or("").to_owned(),
        log_fingerprint(log_data.as_ref()),
    );
    if reported.get(&deployment_id) == Some(&dedup_key) {
        return true;
    }

    let description = format_status_description(
        gh_state,
        phase,
        host.as_deref(),
        &store_path,
        log_duration_seconds(log_data.as_ref()),
    );
    let (log_url, env_url, switch_log_url) = resolve_status_urls(
        meta.as_ref(),
        build_id,
        hydra_url,
        deploy_logs_url,
        host.as_deref(),
        deployment_id,
        log_data.is_some(),
    );
    let effective_log_url = switch_log_url.as_deref().or(log_url.as_deref());
    let mut active_dep_id = meta
        .as_ref()
        .map_or(deployment_id, |m| m.effective_deployment_id(deployment_id));
    let was_timed_out = meta.as_ref().is_some_and(|m| m.timed_out);
    let mut meta_dirty = false;
    let deploy_ctx = SyncDeploymentCtx {
        repo,
        gh_state,
        description: &description,
        effective_log_url,
        env_url: env_url.as_deref(),
        host: host.as_deref(),
        store_path: &store_path,
    };
    let mut ok = sync_deployment_status(
        gh,
        &deploy_ctx,
        &mut meta,
        &mut active_dep_id,
        &mut meta_dirty,
        log,
    )
    .await;

    if let (Some(h), Some(m)) = (host.as_deref(), meta.as_mut())
        && m.rev.as_deref().is_some_and(is_sha40)
    {
        let check_ctx = CheckSyncCtx {
            repo,
            host: h,
            gh_state,
            phase,
            active_dep_id,
            log_data: log_data.as_ref(),
            effective_log_url,
            switch_log_url: switch_log_url.as_deref(),
            was_timed_out,
        };
        match sync_check_run(gh, m, &check_ctx, now_fn, log).await {
            Ok(dirty) => meta_dirty |= dirty,
            Err(()) => ok = false,
        }
    } else if was_timed_out && let Some(m) = meta.as_mut() {
        m.timed_out = false;
        meta_dirty = true;
    }

    if meta_dirty && let Some(m) = meta.as_ref() {
        persist_meta(nats, m, deployment_id).await;
    }
    if ok {
        reported.insert(deployment_id, dedup_key);
    }
    ok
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

struct TimeoutTarget<'a> {
    host: &'a str,
    store_path: &'a str,
    deployment_id: u64,
    active_dep_id: u64,
    last_state: Option<&'a str>,
    queued_timeout: u64,
    now_secs: f64,
}

#[allow(clippy::cast_possible_truncation)]
async fn mark_deployment_timed_out<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    repo: &str,
    meta: &mut DeployMeta,
    target: TimeoutTarget<'_>,
    reported: Option<&mut ReportedMap>,
    log: &(dyn Fn(&str) + Send + Sync),
) -> bool {
    let timeout_desc = format!("Timed out waiting for {} (offline/asleep)", target.host);
    let mut ok = if matches!(target.last_state, Some("queued") | None)
        && let Err(err) = gh
            .create_deployment_status(
                repo,
                target.active_dep_id,
                CreateDeploymentStatus {
                    state: "inactive",
                    description: &timeout_desc,
                    log_url: meta.non_empty_log_url(),
                    environment_url: meta.non_empty_environment_url(),
                    auto_inactive: None,
                },
            )
            .await
    {
        log(&format!(
            "Warning: failed to mark deployment {} inactive on timeout: {err}",
            target.active_dep_id
        ));
        false
    } else {
        true
    };

    if let Some(check_id) = meta.check_run_id.filter(|_| !meta.check_run_completed) {
        let minutes = (target.queued_timeout / 60).max(1);
        let completed_at = utc_now_iso(target.now_secs as i64);
        match gh
            .update_check_run(
                repo,
                check_id,
                UpdateCheckRun {
                    status: Some("completed"),
                    conclusion: Some("skipped"),
                    details_url: meta.non_empty_log_url(),
                    completed_at: Some(&completed_at),
                    output: Some(CheckOutput {
                        title: truncate_description(
                            &format!("Timed out waiting for {} (offline)", target.host),
                            140,
                        ),
                        summary: format!(
                            "Waited {minutes}m for `{}` to pick up `{}`.\n\nThis deployment will automatically report status and update checks when `{}` resumes and switches.",
                            target.host, target.store_path, target.host
                        ),
                        text: None,
                    }),
                },
            )
            .await
        {
            Ok(_) => {
                meta.check_run_completed = true;
                meta.last_check_key = Some("timed_out".to_owned());
            }
            Err(err) => {
                log(&format!(
                    "Warning: failed to skip check run {check_id} on timeout: {err}"
                ));
                ok = false;
            }
        }
    }

    if ok {
        meta.timed_out = true;
        persist_meta(nats, meta, target.deployment_id).await;
        if let Some(map) = reported {
            map.remove(&target.deployment_id);
        }
        log(&format!(
            "Marked deployment {} for {} inactive after offline timeout",
            target.active_dep_id, target.host
        ));
    }
    ok
}

/// Mark stale queued deployments inactive after `queued_timeout` seconds.
#[allow(clippy::cast_precision_loss)]
pub async fn check_queued_timeouts<G: GitHubApi, S: NatsStore>(
    gh: &G,
    nats: &S,
    repo: &str,
    queued_timeout: u64,
    mut reported: Option<&mut ReportedMap>,
    now_secs: f64,
    log: &(dyn Fn(&str) + Send + Sync),
) -> usize {
    let mut timed_out_count = 0;

    for key in nats.list_host_meta_keys().await {
        let Some(mut meta) = get_json::<S, DeployMeta>(nats, "deploy_meta", &key).await else {
            continue;
        };
        if meta.timed_out {
            continue;
        }
        let (Some(host), Some(store_path), Some(deployment_id), Some(queued_at)) = (
            meta.host.clone().filter(|h| !h.is_empty()),
            meta.store_path.clone(),
            meta.deployment_id,
            meta.queued_at,
        ) else {
            continue;
        };
        if now_secs - (queued_at as f64) < (queued_timeout as f64) {
            continue;
        }

        let status_raw = nats.get("status", &host).await;
        if status_matches_deploy(status_raw.as_deref(), &store_path, deployment_id) {
            continue;
        }

        let active_dep_id = meta.effective_deployment_id(deployment_id);
        let last_state = match gh.get_latest_deployment_status(repo, active_dep_id).await {
            Ok((state, _)) => state,
            Err(err) => {
                log(&format!(
                    "Warning: failed to check status of deployment {active_dep_id} for timeout: {err}"
                ));
                continue;
            }
        };
        if !matches!(last_state.as_deref(), Some("queued" | "inactive") | None) {
            continue;
        }

        if mark_deployment_timed_out(
            gh,
            nats,
            repo,
            &mut meta,
            TimeoutTarget {
                host: &host,
                store_path: &store_path,
                deployment_id,
                active_dep_id,
                last_state: last_state.as_deref(),
                queued_timeout,
                now_secs,
            },
            reported.as_deref_mut(),
            log,
        )
        .await
        {
            timed_out_count += 1;
        }
    }

    timed_out_count
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).expect("register SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Subscribe to NATS `status` KV updates, sweep offline timeouts, and optionally serve logs.
///
/// # Errors
/// Returns [`DaemonError`] if initializing buckets fails or binding the embedded log server fails.
pub async fn run_status_daemon<G: GitHubApi>(
    cfg: &StatusConfig,
    nats: &NatsKvClient,
    gh: &G,
    log: &(dyn Fn(&str) + Send + Sync),
) -> Result<i32, DaemonError> {
    nats.ensure_all_buckets().await?;
    let mut reported: ReportedMap = HashMap::new();

    let (shutdown_tx, mut stop_rx) = watch::channel(false);
    let signal_tx = shutdown_tx.clone();
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = signal_tx.send(true);
    });

    let server_handle = if let Some(listen) = cfg.log_server_listen.as_deref() {
        let server = start_log_server(listen, nats.clone(), stop_rx.clone())
            .await
            .map_err(DaemonError::LogServer)?;
        log(&format!(
            "Listening for private deploy logs on http://{}",
            server.addr
        ));
        Some(server.task)
    } else {
        None
    };

    let mut ticker = tokio::time::interval(Duration::from_secs(TIMEOUT_CHECK_INTERVAL_SECONDS));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        if *stop_rx.borrow() {
            break;
        }
        let mut watch = match nats.watch_status().await {
            Ok(stream) => stream,
            Err(err) => {
                log(&format!(
                    "Warning: failed to watch NATS status bucket: {err}"
                ));
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    () = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };

        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                _ = ticker.tick() => {
                    check_queued_timeouts(
                        gh,
                        nats,
                        &cfg.repo,
                        cfg.queued_timeout,
                        Some(&mut reported),
                        current_epoch_secs(),
                        log,
                    )
                    .await;
                }
                maybe_item = watch.next() => match maybe_item {
                    Some(Ok(entry)) => {
                        if let Some(line) = status_line_from_entry(&entry) {
                            handle_status_line(
                                &line,
                                gh,
                                nats,
                                &cfg.repo,
                                &cfg.hydra_url,
                                &mut reported,
                                cfg.deploy_logs_url.as_deref(),
                                &current_epoch_secs,
                                log,
                            )
                            .await;
                        }
                    }
                    Some(Err(err)) => {
                        log(&format!("Warning: NATS status watch error: {err}"));
                        break;
                    }
                    None => break,
                }
            }
        }

        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = stop_rx.changed() => break,
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }

    let _ = shutdown_tx.send(true);
    signal_task.abort();
    if let Some(task) = server_handle {
        let _ = task.await;
    }
    Ok(0)
}

/// Errors emitted when starting the `status` daemon.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Nats(#[from] NatsError),
    #[error("failed to start deploy log server: {0}")]
    LogServer(String),
}
