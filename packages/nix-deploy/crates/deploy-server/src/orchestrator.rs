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
            log_tx,
            self_host,
            peer_wait_timeout,
            queued_timeout_secs,
            allowlisted_hosts: Arc::new(allowlisted_hosts),
            tasks: TaskTracker::new(),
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
            if !self.allowlisted_hosts.is_empty()
                && !self.allowlisted_hosts.iter().any(|h| h == &entry.host)
            {
                log(&format!("Skipping unallowlisted host {:?}", entry.host));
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
        let host_for_lookup = entry.host.clone();
        let latest = self
            .store
            .run(move |store| store.latest_deployment_for_host(&host_for_lookup))
            .await?;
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
        let new_dep = NewDeployment {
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
        };
        let dep = self
            .store
            .run(move |store| store.create_deployment(&new_dep))
            .await?;
        self.github
            .notify_queued(&dep.host, dep.id, prev_id, &ctx.rev)
            .await;
        Ok(Some(dep))
    }

    async fn dispatch_self_after_peers(
        &self,
        self_dep: DeploymentRecord,
        peers: Vec<(String, u64)>,
    ) {
        let deadline = tokio::time::Instant::now() + self.peer_wait_timeout;

        loop {
            let notified = self.sessions.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let mut busy = false;
            for (peer_host, peer_id) in &peers {
                let peer_host_owned = peer_host.clone();
                let Ok(Some(dep)) = self
                    .store
                    .run(move |store| store.latest_deployment_for_host(&peer_host_owned))
                    .await
                else {
                    continue;
                };
                if dep.phase.is_in_progress()
                    || (dep.id == *peer_id
                        && dep.phase == DeployPhase::Queued
                        && self.sessions.is_online(peer_host).await)
                {
                    busy = true;
                    break;
                }
            }
            if !busy || tokio::time::Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(remaining.min(Duration::from_secs(2)), notified).await;
        }

        let self_host_owned = self_dep.host.clone();
        match self
            .store
            .run(move |store| store.latest_deployment_for_host(&self_host_owned))
            .await
        {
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
        if !sent {
            let dep_id = self_dep.id;
            match self
                .store
                .run(move |store| store.reset_waiting_to_queued(dep_id, now_epoch_secs()))
                .await
            {
                Ok(true) => {
                    self.github.notify_phase(&self_dep.host, self_dep.id).await;
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        host = %self_dep.host,
                        deployment_id = self_dep.id,
                        error = %format!("{err:#}"),
                        "failed to reset offline self_host deployment to queued"
                    );
                }
            }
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
        let host_owned = host.to_owned();
        let cur_owned = current_system.map(str::to_owned);
        let booted_owned = booted_system.map(str::to_owned);
        let latest = self
            .store
            .run(move |store| {
                store.record_hello(
                    &host_owned,
                    cur_owned.as_deref(),
                    booted_owned.as_deref(),
                    path_kind,
                    now,
                )?;
                store.latest_deployment_for_host(&host_owned)
            })
            .await?;
        let Some(latest) = latest else {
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
            let host_owned = host.to_owned();
            let cur_owned = current_system.map(str::to_owned);
            let latest_id = latest.id;
            let outcome = self
                .store
                .run(move |store| {
                    store.update_phase(
                        latest_id,
                        &host_owned,
                        &PhaseUpdate {
                            phase: DeployPhase::Succeeded,
                            previous_path: cur_owned.as_deref(),
                            started_at: Some(now),
                            finished_at: Some(now),
                            diff: None,
                            now,
                        },
                    )
                })
                .await?;
            if matches!(outcome, PhaseUpdateOutcome::Updated(_)) {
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
        let dep_id = report.deployment_id;
        let host_owned = host.to_owned();
        let phase = report.phase;
        let previous_path = report.previous_path.clone();
        let started_at = report.started_at;
        let finished_at = report.finished_at;
        let diff = report.diff.clone();
        let outcome = self
            .store
            .run(move |store| {
                store.update_phase(
                    dep_id,
                    &host_owned,
                    &PhaseUpdate {
                        phase,
                        previous_path: previous_path.as_deref(),
                        started_at: Some(started_at),
                        finished_at,
                        diff: diff.as_deref(),
                        now,
                    },
                )
            })
            .await?;
        if let PhaseUpdateOutcome::Updated(ref updated) = outcome {
            self.github.notify_phase(host, report.deployment_id).await;
            if updated.phase.is_terminal() {
                self.sessions.changed.notify_waiters();
                let host_owned = host.to_owned();
                if let Ok(Some(latest)) = self
                    .store
                    .run(move |store| store.latest_deployment_for_host(&host_owned))
                    .await
                    && latest.id != updated.id
                    && latest.phase == DeployPhase::Queued
                    && !latest.superseded
                {
                    let msg = if latest.is_rollback() {
                        ServerMessage::Rollback {
                            deployment_id: latest.id,
                        }
                    } else {
                        ServerMessage::Deploy(DeployCommand {
                            deployment_id: latest.id,
                            store_path: latest.store_path,
                            build_id: latest.build_id,
                            force: latest.force,
                        })
                    };
                    let _ = self.sessions.send(host, msg).await;
                }
            }
        }
        Ok(outcome)
    }

    /// Persist a streamed log chunk (enforcing host ownership) and broadcast it to listeners.
    pub async fn handle_log_chunk(&self, host: &str, deployment_id: u64, seq: u64, text: &str) {
        let host_owned = host.to_owned();
        let text_owned = text.to_owned();
        let res = self
            .store
            .run(move |store| store.append_log_chunk(deployment_id, &host_owned, seq, &text_owned))
            .await;
        match res {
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
        let host_owned = host.to_owned();
        let (prev_latest_id, dep) = self
            .store
            .run(move |store| {
                let prev = store
                    .latest_non_rollback_deployment_for_host(&host_owned)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("no non-rollback deployment found for host {host_owned}")
                    })?;
                let prev_latest_id = store
                    .latest_deployment_for_host(&host_owned)?
                    .map_or(prev.id, |d| d.id);
                let dep = store.create_deployment(&NewDeployment {
                    host: host_owned,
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
                Ok((prev_latest_id, dep))
            })
            .await?;
        self.github
            .notify_queued(
                host,
                dep.id,
                Some(prev_latest_id),
                dep.rev.as_deref().unwrap_or(""),
            )
            .await;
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
        let host_owned = host.to_owned();
        let (prev_id, dep) = self
            .store
            .run(move |store| {
                let prev = store.latest_deployment_for_host(&host_owned)?;
                let dep = store.create_deployment(&NewDeployment {
                    host: host_owned,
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
                Ok((prev.map(|p| p.id), dep))
            })
            .await?;
        self.github.notify_queued(host, dep.id, prev_id, "").await;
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
        let allowlisted = Arc::clone(&self.allowlisted_hosts);
        let pairs = self
            .store
            .run(move |store| {
                let hosts = store.list_hosts(&allowlisted)?;
                let mut pairs = Vec::with_capacity(hosts.len());
                for h in hosts {
                    let latest = store.latest_deployment_for_host(&h.host)?;
                    pairs.push((h, latest));
                }
                Ok(pairs)
            })
            .await?;
        let mut rows = Vec::with_capacity(pairs.len());
        for (h, latest) in pairs {
            let (online, live_path) = self.sessions.status_of(&h.host).await;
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
        let timeout_secs = self.queued_timeout_secs;
        let Ok(candidates) = self
            .store
            .run(move |store| store.list_timeout_candidates(now, timeout_secs))
            .await
        else {
            return;
        };
        for dep in candidates {
            if dep.phase == DeployPhase::WaitingForPeers
                || !self.sessions.is_online(&dep.host).await
            {
                self.github.notify_timeout(&dep.host, dep.id).await;
            }
        }
    }
}
