//! Deployment orchestrator, session registry, phased rollout, and timeout sweeper.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use deploy_protocol::{
    DeployCommand, DeployPhase, HostStatusRow, PathKind, PhaseReport, ServerMessage, is_safe_host,
};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, RwLock, broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::format::{HostBuild, now_epoch_secs};
use crate::github::GitHubApi;
use crate::github_sync::GitHubSync;
use crate::legacy_nats::LegacyNatsBridge;
use crate::store::{
    DeploymentRecord, LogAppendOutcome, NewDeployment, PhaseUpdate, PhaseUpdateOutcome, Store,
};

#[derive(Debug, Clone)]
struct ActiveSession {
    conn_id: u64,
    tx: mpsc::Sender<ServerMessage>,
    path_kind: PathKind,
    cancel: CancellationToken,
}

/// Live registry of authenticated connected `deploy-agent` sessions.
#[derive(Debug, Clone, Default)]
pub struct SessionRegistry {
    inner: Arc<RwLock<HashMap<String, ActiveSession>>>,
    next_id: Arc<AtomicU64>,
    pub changed: Arc<Notify>,
}

impl SessionRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(
        &self,
        host: &str,
        tx: mpsc::Sender<ServerMessage>,
        path_kind: PathKind,
    ) -> (u64, CancellationToken) {
        let conn_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = CancellationToken::new();
        let replaced = self.inner.write().await.insert(
            host.to_owned(),
            ActiveSession {
                conn_id,
                tx,
                path_kind,
                cancel: cancel.clone(),
            },
        );
        if let Some(old) = replaced {
            old.cancel.cancel();
        }
        self.changed.notify_waiters();
        (conn_id, cancel)
    }

    pub async fn unregister(&self, host: &str, conn_id: u64) {
        let mut guard = self.inner.write().await;
        if guard.get(host).is_some_and(|s| s.conn_id == conn_id) {
            guard.remove(host);
            drop(guard);
            self.changed.notify_waiters();
        }
    }

    pub async fn is_current(&self, host: &str, conn_id: u64) -> bool {
        self.inner
            .read()
            .await
            .get(host)
            .is_some_and(|s| s.conn_id == conn_id)
    }

    pub async fn set_path_kind(&self, host: &str, conn_id: u64, path_kind: PathKind) {
        if let Some(session) = self.inner.write().await.get_mut(host)
            && session.conn_id == conn_id
        {
            session.path_kind = path_kind;
        }
    }

    pub async fn send(&self, host: &str, msg: ServerMessage) -> bool {
        let target = self
            .inner
            .read()
            .await
            .get(host)
            .map(|s| (s.tx.clone(), s.cancel.clone()));
        let Some((tx, cancel)) = target else {
            return false;
        };
        match tx.try_send(msg) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::warn!(host, "agent control channel full; disconnecting slow peer");
                cancel.cancel();
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }

    pub async fn is_online(&self, host: &str) -> bool {
        self.inner.read().await.contains_key(host)
    }

    pub async fn status_of(&self, host: &str) -> (bool, Option<PathKind>) {
        self.inner
            .read()
            .await
            .get(host)
            .map_or((false, None), |s| (true, Some(s.path_kind)))
    }

    pub async fn online_hosts(&self) -> Vec<String> {
        self.inner.read().await.keys().cloned().collect()
    }
}

/// Parameters for dispatching a Hydra evaluation batch.
#[derive(Debug, Clone)]
pub struct BatchContext {
    pub rev: String,
    pub req_build_id: u64,
    pub runlog_uuid: Option<String>,
    pub log_url: String,
    pub hydra_web_base: String,
}

/// Core coordination service shared by the Iroh hub, control socket, log server, and sweeper.
pub struct Orchestrator<G: GitHubApi> {
    pub store: Store,
    pub sessions: SessionRegistry,
    pub github: GitHubSync<G>,
    pub legacy_nats: Option<LegacyNatsBridge>,
    pub log_tx: broadcast::Sender<(u64, u64, String)>,
    pub self_host: Option<String>,
    pub peer_wait_timeout: Duration,
    pub queued_timeout_secs: u64,
    pub allowlisted_hosts: Arc<Vec<String>>,
    tasks: TaskTracker,
}

impl<G: GitHubApi> Clone for Orchestrator<G> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            sessions: self.sessions.clone(),
            github: self.github.clone(),
            legacy_nats: self.legacy_nats.clone(),
            log_tx: self.log_tx.clone(),
            self_host: self.self_host.clone(),
            peer_wait_timeout: self.peer_wait_timeout,
            queued_timeout_secs: self.queued_timeout_secs,
            allowlisted_hosts: Arc::clone(&self.allowlisted_hosts),
            tasks: self.tasks.clone(),
        }
    }
}

impl<G: GitHubApi> std::fmt::Debug for Orchestrator<G> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Orchestrator")
            .field("self_host", &self.self_host)
            .field("allowlisted_hosts", &self.allowlisted_hosts)
            .finish_non_exhaustive()
    }
}

impl<G: GitHubApi> Orchestrator<G> {
    #[must_use]
    pub fn new(
        store: Store,
        github: GitHubSync<G>,
        legacy_nats: Option<LegacyNatsBridge>,
        self_host: Option<String>,
        peer_wait_timeout: Duration,
        queued_timeout_secs: u64,
        allowlisted_hosts: Vec<String>,
    ) -> Self {
        let (log_tx, _) = broadcast::channel(512);
        Self {
            store,
            sessions: SessionRegistry::new(),
            github,
            legacy_nats,
            log_tx,
            self_host,
            peer_wait_timeout,
            queued_timeout_secs,
            allowlisted_hosts: Arc::new(allowlisted_hosts),
            tasks: TaskTracker::new(),
        }
    }

    fn spawn_legacy_mirror(&self, dep: &DeploymentRecord) {
        if let Some(bridge) = self.legacy_nats.clone() {
            let host = dep.host.clone();
            let store_path = dep.store_path.clone();
            let dep_id = dep.id;
            let build_id = dep.build_id;
            self.tasks.spawn(async move {
                bridge
                    .mirror_config(&host, &store_path, Some(dep_id), build_id)
                    .await;
            });
        }
    }

    fn validate_operator_host(&self, host: &str) -> anyhow::Result<()> {
        if !is_safe_host(host) {
            anyhow::bail!("invalid host name {host:?}");
        }
        if !self.allowlisted_hosts.is_empty() && !self.allowlisted_hosts.iter().any(|h| h == host) {
            anyhow::bail!("host {host:?} is not in allowlisted peers");
        }
        Ok(())
    }

    /// Wait up to `timeout` for background orchestrator tasks and GitHub sync workers to drain.
    pub async fn shutdown(&self, timeout: Duration) {
        self.tasks.close();
        let deadline = tokio::time::Instant::now() + timeout;
        if tokio::time::timeout(timeout, self.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(?timeout, "orchestrator background tasks drain timed out");
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.github.shutdown(remaining).await;
    }

    /// Dispatch a Hydra evaluation batch with phased rollout holding `self_host` behind online peers.
    ///
    /// # Errors
    /// Returns an error if SQLite persistence fails.
    pub async fn dispatch_batch(
        &self,
        builds: &[HostBuild],
        ctx: &BatchContext,
        log: &(dyn Fn(&str) + Send + Sync),
    ) -> anyhow::Result<()> {
        let mut peer_deployments: Vec<(String, u64)> = Vec::new();
        let mut self_entry: Option<&HostBuild> = None;

        for entry in builds {
            if !is_safe_host(&entry.host) {
                log(&format!("Skipping invalid host {:?}", entry.host));
                continue;
            }
            if self.self_host.as_deref() == Some(entry.host.as_str()) {
                self_entry = Some(entry);
                continue;
            }
            let Some(dep) = self
                .create_batch_deployment(entry, ctx, DeployPhase::Queued, log)
                .await?
            else {
                continue;
            };
            peer_deployments.push((dep.host.clone(), dep.id));
            let online = self
                .sessions
                .send(
                    &dep.host,
                    ServerMessage::Deploy(DeployCommand {
                        deployment_id: dep.id,
                        store_path: dep.store_path.clone(),
                        build_id: dep.build_id,
                        force: false,
                    }),
                )
                .await;
            log(&format!(
                "Queued {} -> {} (deployment #{}, {})",
                dep.host,
                dep.store_path,
                dep.id,
                if online {
                    "dispatched"
                } else {
                    "offline; will deploy on reconnect"
                }
            ));
        }

        if let Some(entry) = self_entry {
            let initial_phase = if peer_deployments.is_empty() {
                DeployPhase::Queued
            } else {
                DeployPhase::WaitingForPeers
            };
            if let Some(self_dep) = self
                .create_batch_deployment(entry, ctx, initial_phase, log)
                .await?
            {
                if peer_deployments.is_empty() {
                    let online = self
                        .sessions
                        .send(
                            &self_dep.host,
                            ServerMessage::Deploy(DeployCommand {
                                deployment_id: self_dep.id,
                                store_path: self_dep.store_path.clone(),
                                build_id: self_dep.build_id,
                                force: false,
                            }),
                        )
                        .await;
                    log(&format!(
                        "Queued {} -> {} (deployment #{}, {})",
                        self_dep.host,
                        self_dep.store_path,
                        self_dep.id,
                        if online {
                            "dispatched"
                        } else {
                            "offline; will deploy on reconnect"
                        }
                    ));
                } else {
                    self.github.notify_phase(&self_dep.host, self_dep.id).await;
                    let orch = self.clone();
                    log(&format!(
                        "Queued {} -> {} (deployment #{}, waiting for online peers)",
                        self_dep.host, self_dep.store_path, self_dep.id
                    ));
                    self.tasks.spawn(async move {
                        orch.dispatch_self_after_peers(self_dep, peer_deployments)
                            .await;
                    });
                }
            }
        }
        Ok(())
    }

    async fn create_batch_deployment(
        &self,
        entry: &HostBuild,
        ctx: &BatchContext,
        initial_phase: DeployPhase,
        log: &(dyn Fn(&str) + Send + Sync),
    ) -> anyhow::Result<Option<DeploymentRecord>> {
        let latest = self.store.latest_deployment_for_host(&entry.host)?;
        if let Some(prev) = latest.as_ref()
            && prev.store_path == entry.store_path
            && !matches!(
                prev.phase,
                DeployPhase::RolledBack
                    | DeployPhase::FailedRealise
                    | DeployPhase::FailedSwitch
                    | DeployPhase::FailedRollback
            )
        {
            log(&format!(
                "Skipping {}: {} already queued/active (#{})",
                entry.host, entry.store_path, prev.id
            ));
            return Ok(None);
        }
        let prev_id = latest.as_ref().map(|d| d.id);
        let env_url = format!("{}/build/{}", ctx.hydra_web_base, entry.build_id);
        let dep = self.store.create_deployment(&NewDeployment {
            host: entry.host.clone(),
            rev: (!ctx.rev.is_empty()).then(|| ctx.rev.clone()),
            store_path: entry.store_path.clone(),
            build_id: Some(entry.build_id),
            req_build_id: Some(ctx.req_build_id),
            runlog_uuid: ctx.runlog_uuid.clone(),
            log_url: Some(ctx.log_url.clone()),
            environment_url: Some(env_url),
            now: now_epoch_secs(),
            force: false,
            initial_phase,
            is_rollback: false,
        })?;
        self.github
            .notify_queued(&dep.host, dep.id, prev_id, &ctx.rev)
            .await;
        self.spawn_legacy_mirror(&dep);
        Ok(Some(dep))
    }

    async fn dispatch_self_after_peers(
        &self,
        self_dep: DeploymentRecord,
        peers: Vec<(String, u64)>,
    ) {
        let deadline = tokio::time::Instant::now() + self.peer_wait_timeout;

        loop {
            let mut busy = false;
            for (peer_host, peer_id) in &peers {
                if !self.sessions.is_online(peer_host).await {
                    continue;
                }
                if let Ok(Some(dep)) = self.store.get_deployment(*peer_id)
                    && !dep.phase.is_terminal()
                {
                    busy = true;
                    break;
                }
            }
            if !busy || tokio::time::Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_secs(2)),
                self.sessions.changed.notified(),
            )
            .await;
        }

        match self.store.latest_deployment_for_host(&self_dep.host) {
            Ok(Some(cur)) if cur.id == self_dep.id && cur.phase == DeployPhase::WaitingForPeers => {
            }
            Ok(_) => {
                tracing::debug!(
                    host = %self_dep.host,
                    deployment_id = self_dep.id,
                    "skipping stale self_host dispatch"
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    host = %self_dep.host,
                    deployment_id = self_dep.id,
                    error = %format!("{err:#}"),
                    "failed to re-check self_host deployment before dispatch"
                );
                return;
            }
        }

        let sent = self
            .sessions
            .send(
                &self_dep.host,
                ServerMessage::Deploy(DeployCommand {
                    deployment_id: self_dep.id,
                    store_path: self_dep.store_path,
                    build_id: self_dep.build_id,
                    force: false,
                }),
            )
            .await;
        if !sent
            && let Err(err) = self
                .store
                .reset_waiting_to_queued(self_dep.id, now_epoch_secs())
        {
            tracing::warn!(
                host = %self_dep.host,
                deployment_id = self_dep.id,
                error = %format!("{err:#}"),
                "failed to reset offline self_host deployment to queued"
            );
        }
    }

    /// Reconcile an agent `Hello` with SQLite desired state.
    ///
    /// # Errors
    /// Returns an error if SQLite operations fail.
    pub async fn handle_hello(
        &self,
        host: &str,
        conn_id: u64,
        current_system: Option<&str>,
        booted_system: Option<&str>,
        active_deployment_id: Option<u64>,
        path_kind: PathKind,
    ) -> anyhow::Result<Option<ServerMessage>> {
        if !self.sessions.is_current(host, conn_id).await {
            return Ok(None);
        }
        let now = now_epoch_secs();
        self.store
            .record_hello(host, current_system, booted_system, path_kind, now)?;
        let Some(latest) = self.store.latest_deployment_for_host(host)? else {
            return Ok(None);
        };
        if active_deployment_id == Some(latest.id) {
            return Ok(None);
        }
        if !self.sessions.is_current(host, conn_id).await {
            return Ok(None);
        }
        if !latest.phase.is_terminal()
            && !latest.force
            && !latest.is_rollback()
            && current_system == Some(latest.store_path.as_str())
        {
            if matches!(
                self.store.update_phase(
                    latest.id,
                    host,
                    &PhaseUpdate {
                        phase: DeployPhase::Succeeded,
                        previous_path: current_system,
                        started_at: Some(now),
                        finished_at: Some(now),
                        diff: None,
                        now,
                    },
                )?,
                PhaseUpdateOutcome::Updated(_)
            ) {
                self.github.notify_phase(host, latest.id).await;
                self.sessions.changed.notify_waiters();
            }
            return Ok(None);
        }
        if latest.phase == DeployPhase::Queued {
            if latest.is_rollback() {
                return Ok(Some(ServerMessage::Rollback {
                    deployment_id: latest.id,
                }));
            }
            return Ok(Some(ServerMessage::Deploy(DeployCommand {
                deployment_id: latest.id,
                store_path: latest.store_path,
                build_id: latest.build_id,
                force: latest.force,
            })));
        }
        Ok(None)
    }

    /// Persist a `PhaseReport` from an authenticated agent and enqueue GitHub sync.
    ///
    /// # Errors
    /// Returns an error if SQLite persistence fails.
    pub async fn handle_phase_update(
        &self,
        host: &str,
        report: &PhaseReport,
    ) -> anyhow::Result<PhaseUpdateOutcome> {
        let now = now_epoch_secs();
        let outcome = self.store.update_phase(
            report.deployment_id,
            host,
            &PhaseUpdate {
                phase: report.phase,
                previous_path: report.previous_path.as_deref(),
                started_at: Some(report.started_at),
                finished_at: report.finished_at,
                diff: report.diff.as_deref(),
                now,
            },
        )?;
        if let PhaseUpdateOutcome::Updated(ref updated) = outcome {
            self.github.notify_phase(host, report.deployment_id).await;
            if updated.phase.is_terminal() {
                self.sessions.changed.notify_waiters();
            }
        }
        Ok(outcome)
    }

    /// Persist a streamed log chunk (enforcing host ownership) and broadcast it to listeners.
    pub fn handle_log_chunk(&self, host: &str, deployment_id: u64, seq: u64, text: &str) {
        match self.store.append_log_chunk(deployment_id, host, seq, text) {
            Ok(LogAppendOutcome::Inserted {
                seq: stored_seq,
                text: stored_text,
            }) => {
                let _ = self.log_tx.send((deployment_id, stored_seq, stored_text));
            }
            Ok(LogAppendOutcome::Ignored) => {}
            Ok(LogAppendOutcome::WrongHost) => {
                tracing::warn!(host, deployment_id, seq, "rejected cross-host log chunk");
            }
            Err(err) => {
                tracing::warn!(host, deployment_id, seq, error = %format!("{err:#}"), "failed to append log chunk");
            }
        }
    }

    /// Re-queue the latest non-rollback desired store path for `host` with `force = true`.
    ///
    /// # Errors
    /// Returns an error if the host is invalid/unallowlisted, has no prior deployable entry, or SQLite fails.
    pub async fn retry_host(&self, host: &str) -> anyhow::Result<DeploymentRecord> {
        self.validate_operator_host(host)?;
        let prev = self
            .store
            .latest_non_rollback_deployment_for_host(host)?
            .ok_or_else(|| anyhow::anyhow!("no non-rollback deployment found for host {host}"))?;
        let prev_latest_id = self
            .store
            .latest_deployment_for_host(host)?
            .map_or(prev.id, |d| d.id);
        let dep = self.store.create_deployment(&NewDeployment {
            host: host.to_owned(),
            rev: prev.rev,
            store_path: prev.store_path,
            build_id: prev.build_id,
            req_build_id: prev.req_build_id,
            runlog_uuid: prev.runlog_uuid,
            log_url: prev.log_url,
            environment_url: prev.environment_url,
            now: now_epoch_secs(),
            force: true,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })?;
        self.github
            .notify_queued(
                host,
                dep.id,
                Some(prev_latest_id),
                dep.rev.as_deref().unwrap_or(""),
            )
            .await;
        self.spawn_legacy_mirror(&dep);
        let _ = self
            .sessions
            .send(
                host,
                ServerMessage::Deploy(DeployCommand {
                    deployment_id: dep.id,
                    store_path: dep.store_path.clone(),
                    build_id: dep.build_id,
                    force: true,
                }),
            )
            .await;
        Ok(dep)
    }

    /// Trigger a rollback to the previous NixOS generation on `host`.
    ///
    /// # Errors
    /// Returns an error if the host is invalid/unallowlisted or SQLite fails.
    pub async fn rollback_host(&self, host: &str) -> anyhow::Result<DeploymentRecord> {
        self.validate_operator_host(host)?;
        let prev = self.store.latest_deployment_for_host(host)?;
        let dep = self.store.create_deployment(&NewDeployment {
            host: host.to_owned(),
            rev: None,
            store_path: "rollback".to_owned(),
            build_id: None,
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: now_epoch_secs(),
            force: true,
            initial_phase: DeployPhase::Queued,
            is_rollback: true,
        })?;
        self.github
            .notify_queued(host, dep.id, prev.map(|p| p.id), "")
            .await;
        let _ = self
            .sessions
            .send(
                host,
                ServerMessage::Rollback {
                    deployment_id: dep.id,
                },
            )
            .await;
        Ok(dep)
    }

    /// Return current fleet status rows for CLI and web UI.
    ///
    /// # Errors
    /// Returns an error if SQLite fails.
    pub async fn status_snapshot(&self) -> anyhow::Result<Vec<HostStatusRow>> {
        let hosts = self.store.list_hosts(&self.allowlisted_hosts)?;
        let mut rows = Vec::with_capacity(hosts.len());
        for h in hosts {
            let (online, live_path) = self.sessions.status_of(&h.host).await;
            let latest = self.store.latest_deployment_for_host(&h.host)?;
            rows.push(HostStatusRow {
                host: h.host,
                online,
                path_kind: live_path.unwrap_or(h.path_kind),
                current_system: h.current_system,
                desired_store_path: h.desired_store_path,
                latest_deployment_id: latest.as_ref().map(|d| d.id),
                phase: latest.as_ref().map(|d| d.phase),
                updated_at: latest.map(|d| d.updated_at).or(h.last_seen_at),
            });
        }
        Ok(rows)
    }

    /// Mark stale queued offline deployments inactive on GitHub.
    pub async fn sweep_timeouts(&self, now: i64) {
        let Ok(candidates) = self
            .store
            .list_timeout_candidates(now, self.queued_timeout_secs)
        else {
            return;
        };
        for dep in candidates {
            if !self.sessions.is_online(&dep.host).await {
                self.github.notify_timeout(&dep.host, dep.id).await;
            }
        }
    }
}
