//! Persistent `deploy-agent` daemon connecting to `deploy-server` over Iroh.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context;
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{
    AgentMessage, DEPLOY_ALPN, DeployCommand, DeployPhase, FailedRollbackStage, PathKind,
    PhaseReport, RecoverySummary, ServerMessage, StreamKind, WorkerMessage, WorkerReply,
    is_safe_store_path,
};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use tokio::io::AsyncWrite;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::cache_proxy::{CacheProxyHandle, connection_path_kind, start_cache_proxy};
use crate::recovery::{
    RejectedClosureRecord, clear_rejected_closure, find_rejected_closure, record_rejected_closure,
};
use crate::state::{
    ActiveDeploymentRecord, list_pending_reports, pending_report_path, read_active_deployment,
    read_pending_report, read_system_link, remove_active_deployment, remove_pending_report,
    write_active_deployment, write_pending_report,
};
use crate::switch::{HostRole, RollbackMode, SleepInhibit, SwitchPolicy};

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const ACTIVE_MAX_BACKOFF: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const OPEN_BI_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const PROXY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const WORKER_IO_TIMEOUT: Duration = Duration::from_secs(10);
const IS_ACTIVE_TIMEOUT: Duration = Duration::from_secs(5);
const SYSTEMD_RUN_TIMEOUT: Duration = Duration::from_secs(30);
const RESYNC_POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_WORKER_CONNS: usize = 32;
const CONTROL_OUTBOX_CAPACITY: usize = 128;
const LOG_OUTBOX_CAPACITY: usize = 64;
const SWITCH_UNIT: &str = "deploy-switch";

/// Whether local LAN mDNS peer discovery is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdnsMode {
    Enabled,
    Disabled,
}

/// Runtime configuration for `deploy-agent daemon`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub host: String,
    pub server_endpoint_id: EndpointId,
    pub state_dir: PathBuf,
    pub worker_socket: PathBuf,
    pub policy: SwitchPolicy,
    pub server_addr_hints: Vec<SocketAddr>,
    pub mdns: MdnsMode,
}

/// Abstract launcher for transient `deploy-switch` units so daemon tests stay offline.
pub trait SwitchLauncher: Send + Sync + 'static {
    fn is_active(&self) -> impl Future<Output = bool> + Send;
    fn launch_deploy(
        &self,
        cfg: &DaemonConfig,
        cmd: &DeployCommand,
        cache_proxy_url: &str,
        cache_priority: u16,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn launch_rollback(
        &self,
        cfg: &DaemonConfig,
        deployment_id: u64,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// Production launcher invoking `systemd-run --collect --unit=deploy-switch`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemdSwitchLauncher;

/// Build the `deploy-agent switch ...` CLI arguments for a transient switch unit.
#[must_use]
pub fn switch_subcommand_args(
    cfg: &DaemonConfig,
    deployment_id: u64,
    store_path: &str,
    rollback_only: bool,
    force: bool,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "switch".into(),
        "--deployment-id".into(),
        deployment_id.to_string().into(),
        "--store-path".into(),
        store_path.into(),
        "--worker-socket".into(),
        cfg.worker_socket.as_os_str().to_owned(),
        "--state-dir".into(),
        cfg.state_dir.as_os_str().to_owned(),
        "--confirm-timeout".into(),
        cfg.policy.confirm_timeout_secs.to_string().into(),
    ];
    if cfg.policy.role == HostRole::SelfHost {
        args.push("--self-host".into());
    }
    if cfg.policy.rollback == RollbackMode::Disabled {
        args.push("--no-rollback".into());
    }
    if cfg.policy.inhibit_sleep == SleepInhibit::Enabled {
        args.push("--inhibit-sleep".into());
    }
    for unit in &cfg.policy.critical_units {
        args.push("--critical-unit".into());
        args.push(unit.into());
    }
    if rollback_only {
        args.push("--rollback-only".into());
    } else if force {
        args.push("--force".into());
    }
    args
}

impl SystemdSwitchLauncher {
    fn base_args(
        cfg: &DaemonConfig,
        deployment_id: u64,
        store_path: &str,
        rollback_only: bool,
        force: bool,
    ) -> anyhow::Result<Command> {
        let exe = std::env::current_exe().context("resolve deploy-agent binary path")?;
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--collect", "--unit", SWITCH_UNIT, "--setenv=HOME=/root"]);
        if let Some(path) = std::env::var_os("PATH") {
            let mut env_arg = std::ffi::OsString::from("--setenv=PATH=");
            env_arg.push(path);
            cmd.arg(env_arg);
        }
        for key in ["NIX_REMOTE", "NIX_SSL_CERT_FILE", "NIX_PATH"] {
            if let Some(val) = std::env::var_os(key) {
                let mut env_arg = std::ffi::OsString::from(format!("--setenv={key}="));
                env_arg.push(val);
                cmd.arg(env_arg);
            }
        }
        cmd.arg("--").arg(exe).args(switch_subcommand_args(
            cfg,
            deployment_id,
            store_path,
            rollback_only,
            force,
        ));
        Ok(cmd)
    }

    async fn run_cmd(mut cmd: Command) -> anyhow::Result<()> {
        cmd.kill_on_drop(true).stdin(Stdio::null());
        let status = tokio::time::timeout(SYSTEMD_RUN_TIMEOUT, cmd.status())
            .await
            .with_context(|| format!("systemd-run timed out after {SYSTEMD_RUN_TIMEOUT:?}"))?
            .context("spawn systemd-run")?;
        anyhow::ensure!(status.success(), "systemd-run exited with {status}");
        Ok(())
    }
}

impl SwitchLauncher for SystemdSwitchLauncher {
    async fn is_active(&self) -> bool {
        let mut cmd = Command::new("systemctl");
        cmd.args(["is-active", &format!("{SWITCH_UNIT}.service")])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let Ok(Ok(out)) = tokio::time::timeout(IS_ACTIVE_TIMEOUT, cmd.output()).await else {
            return false;
        };
        matches!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "active" | "activating" | "deactivating"
        )
    }

    async fn launch_deploy(
        &self,
        cfg: &DaemonConfig,
        deploy: &DeployCommand,
        cache_proxy_url: &str,
        cache_priority: u16,
    ) -> anyhow::Result<()> {
        let mut cmd = Self::base_args(
            cfg,
            deploy.deployment_id,
            &deploy.store_path,
            false,
            deploy.force,
        )?;
        if cfg.policy.role == HostRole::Agent {
            cmd.args([
                "--cache-proxy-url",
                cache_proxy_url,
                "--cache-priority",
                &cache_priority.to_string(),
            ]);
        }
        Self::run_cmd(cmd).await
    }

    async fn launch_rollback(&self, cfg: &DaemonConfig, deployment_id: u64) -> anyhow::Result<()> {
        let cmd = Self::base_args(cfg, deployment_id, "", true, false)?;
        Self::run_cmd(cmd).await
    }
}

#[derive(Clone)]
struct Outbox {
    control_tx: mpsc::Sender<AgentMessage>,
    log_tx: mpsc::Sender<AgentMessage>,
}

struct SharedState {
    conn_tx: watch::Sender<Option<Connection>>,
    outbox: Mutex<Option<Outbox>>,
    verify_waiters: Mutex<HashMap<u64, oneshot::Sender<()>>>,
    ack_waiters: Mutex<HashMap<u64, oneshot::Sender<()>>>,
    active_deployment: Mutex<Option<ActiveDeploymentRecord>>,
    next_nonce: AtomicU64,
    resync_pending: AtomicBool,
    resync_watcher_active: AtomicBool,
}

impl SharedState {
    fn new(initial_active: Option<ActiveDeploymentRecord>) -> Self {
        let (conn_tx, _) = watch::channel(None);
        Self {
            conn_tx,
            outbox: Mutex::new(None),
            verify_waiters: Mutex::new(HashMap::new()),
            ack_waiters: Mutex::new(HashMap::new()),
            active_deployment: Mutex::new(initial_active),
            next_nonce: AtomicU64::new(1),
            resync_pending: AtomicBool::new(false),
            resync_watcher_active: AtomicBool::new(false),
        }
    }

    async fn set_active_deployment(&self, state_dir: &Path, record: ActiveDeploymentRecord) {
        let mut guard = self.active_deployment.lock().await;
        if let Err(err) = write_active_deployment(state_dir, &record) {
            tracing::warn!(
                deployment_id = record.deployment_id,
                error = %format!("{err:#}"),
                "failed to persist active-deployment.json"
            );
        }
        *guard = Some(record);
    }

    async fn update_active_phase(&self, state_dir: &Path, report: &PhaseReport) {
        let mut guard = self.active_deployment.lock().await;
        let record = if let Some(mut existing) = guard
            .take()
            .filter(|rec| rec.deployment_id == report.deployment_id)
        {
            if existing.store_path.is_empty() {
                existing.store_path.clone_from(&report.store_path);
            }
            if existing.previous_path.is_none() {
                existing.previous_path.clone_from(&report.previous_path);
            }
            existing.last_phase = Some(report.phase);
            existing
        } else {
            ActiveDeploymentRecord {
                deployment_id: report.deployment_id,
                store_path: report.store_path.clone(),
                previous_path: report.previous_path.clone(),
                is_rollback: false,
                last_phase: Some(report.phase),
            }
        };
        if let Err(err) = write_active_deployment(state_dir, &record) {
            tracing::warn!(
                deployment_id = record.deployment_id,
                error = %format!("{err:#}"),
                "failed to update active-deployment.json"
            );
        }
        *guard = Some(record);
    }

    async fn clear_active_deployment(&self, state_dir: &Path, only_if_matches: Option<u64>) {
        let mut guard = self.active_deployment.lock().await;
        if only_if_matches.is_none_or(|id| guard.as_ref().map(|r| r.deployment_id) == Some(id)) {
            remove_active_deployment(state_dir);
            *guard = None;
        }
    }

    async fn take_active_if_matches(
        &self,
        state_dir: &Path,
        only_if_matches: Option<u64>,
    ) -> Option<ActiveDeploymentRecord> {
        let mut guard = self.active_deployment.lock().await;
        let cur = guard.as_ref()?;
        if only_if_matches.is_some_and(|id| cur.deployment_id != id) {
            return None;
        }
        let rec = guard.take();
        drop(guard);
        remove_active_deployment(state_dir);
        rec
    }

    async fn send_control(&self, msg: AgentMessage) -> bool {
        let tx = self
            .outbox
            .lock()
            .await
            .as_ref()
            .map(|o| o.control_tx.clone());
        match tx {
            Some(tx) => tx.send(msg).await.is_ok(),
            None => false,
        }
    }

    async fn try_send_log(&self, msg: AgentMessage) -> bool {
        let tx = self.outbox.lock().await.as_ref().map(|o| o.log_tx.clone());
        let Some(tx) = tx else {
            return false;
        };
        match tx.try_send(msg) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("dropping log chunk: daemon log queue full");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    async fn verify_connectivity(&self, timeout: Duration) -> bool {
        let nonce = self.next_nonce.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.verify_waiters.lock().await.insert(nonce, tx);
        let sent = self
            .send_control(AgentMessage::VerifyRequest { nonce })
            .await;
        if !sent {
            self.verify_waiters.lock().await.remove(&nonce);
            return false;
        }
        let ok = matches!(tokio::time::timeout(timeout, rx).await, Ok(Ok(())));
        self.verify_waiters.lock().await.remove(&nonce);
        ok
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

fn own_uid() -> anyhow::Result<u32> {
    std::fs::metadata("/proc/self")
        .context("stat /proc/self")
        .map(|m| m.uid())
}

fn bind_worker_socket(path: &Path) -> anyhow::Result<(UnixListener, SocketIdentity)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .with_context(|| format!("create worker socket dir {}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("worker socket path must have a valid UTF-8 filename")?;
    let tmp_path = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);
    let listener = UnixListener::bind(&tmp_path)
        .with_context(|| format!("bind temp worker socket {}", tmp_path.display()))?;
    if let Err(err) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("chmod 0600 {}", tmp_path.display()));
    }
    let meta = match std::fs::symlink_metadata(&tmp_path) {
        Ok(m) => m,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| format!("stat {}", tmp_path.display()));
        }
    };
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("rename worker socket {}", path.display()));
    }
    Ok((
        listener,
        SocketIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        },
    ))
}

fn remove_socket_if_matches(path: &Path, expected: SocketIdentity) {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_socket()
        && meta.dev() == expected.dev
        && meta.ino() == expected.ino
    {
        let _ = std::fs::remove_file(path);
    }
}

async fn handle_worker_conn(
    mut stream: UnixStream,
    state: Arc<SharedState>,
    state_dir: PathBuf,
    expected_uid: u32,
) {
    let Ok(cred) = stream.peer_cred() else {
        tracing::warn!("rejected worker connection without peer credentials");
        return;
    };
    if cred.uid() != expected_uid {
        tracing::warn!(
            peer_uid = cred.uid(),
            expected_uid,
            "rejected worker connection from unexpected uid"
        );
        return;
    }
    let Ok(Ok(Some(msg))) = tokio::time::timeout(
        WORKER_IO_TIMEOUT,
        read_frame::<_, WorkerMessage>(&mut stream),
    )
    .await
    else {
        return;
    };
    let reply = match msg {
        WorkerMessage::PhaseUpdate(report) => {
            if report.phase.is_terminal() {
                state
                    .clear_active_deployment(&state_dir, Some(report.deployment_id))
                    .await;
            } else {
                state.update_active_phase(&state_dir, &report).await;
            }
            let _ = state.send_control(AgentMessage::PhaseUpdate(report)).await;
            Some(WorkerReply::Ok)
        }
        WorkerMessage::LogChunk(chunk) => {
            if state.try_send_log(AgentMessage::LogChunk(chunk)).await {
                Some(WorkerReply::Ok)
            } else {
                Some(WorkerReply::Dropped)
            }
        }
        WorkerMessage::VerifyConnectivity { timeout_secs } => {
            let reachable = state
                .verify_connectivity(Duration::from_secs(timeout_secs.max(1)))
                .await;
            Some(WorkerReply::Verified { reachable })
        }
        WorkerMessage::FinalReport(report) => handle_final_report(&state, &state_dir, report).await,
    };
    if let Some(reply) = reply {
        let _ = tokio::time::timeout(WORKER_IO_TIMEOUT, write_frame(&mut stream, &reply)).await;
    }
}

async fn handle_final_report(
    state: &SharedState,
    state_dir: &Path,
    report: PhaseReport,
) -> Option<WorkerReply> {
    let dep_id = report.deployment_id;
    if let Err(err) = write_pending_report(state_dir, &report) {
        tracing::error!(
            deployment_id = dep_id,
            error = %format!("{err:#}"),
            "failed to persist pending report"
        );
        return None;
    }
    if report.phase == DeployPhase::Succeeded {
        let now = jiff::Timestamp::now().as_second();
        if let Err(err) = clear_rejected_closure(state_dir, &report.store_path, now) {
            tracing::warn!(
                deployment_id = dep_id,
                error = %format!("{err:#}"),
                "failed to clear rejected closure on success"
            );
        }
    }
    state.clear_active_deployment(state_dir, Some(dep_id)).await;

    let (tx, rx) = oneshot::channel();
    state.ack_waiters.lock().await.insert(dep_id, tx);
    let sent = state
        .send_control(AgentMessage::PendingReport(report))
        .await;
    let acked = sent
        && matches!(
            tokio::time::timeout(Duration::from_secs(5), rx).await,
            Ok(Ok(()))
        );
    state.ack_waiters.lock().await.remove(&dep_id);
    if acked {
        Some(WorkerReply::Acked)
    } else {
        Some(WorkerReply::Ok)
    }
}

async fn report_launch_failure(
    cfg: &DaemonConfig,
    state: &SharedState,
    deployment_id: u64,
    store_path: String,
    previous_path: Option<String>,
    phase: DeployPhase,
) {
    let now = jiff::Timestamp::now().as_second();
    let report = PhaseReport {
        deployment_id,
        store_path,
        previous_path,
        phase,
        started_at: now,
        finished_at: Some(now),
        diff: None,
        recovery: None,
        quarantined: false,
    };
    if let Err(err) = write_pending_report(&cfg.state_dir, &report) {
        tracing::error!(
            deployment_id,
            error = %format!("{err:#}"),
            "failed to persist launch-failure report"
        );
    }
    let _ = state
        .send_control(AgentMessage::PendingReport(report))
        .await;
}

fn target_endpoint_addr(cfg: &DaemonConfig) -> EndpointAddr {
    cfg.server_addr_hints
        .iter()
        .fold(EndpointAddr::new(cfg.server_endpoint_id), |addr, &hint| {
            addr.with_ip_addr(hint)
        })
}

async fn run_session_writer<W: AsyncWrite + Unpin + Send>(
    mut send: W,
    mut control_rx: mpsc::Receiver<AgentMessage>,
    mut log_rx: mpsc::Receiver<AgentMessage>,
    write_timeout: Duration,
    session_cancel: CancellationToken,
) -> W {
    let mut logs_open = true;
    loop {
        let msg = tokio::select! {
            biased;
            () = session_cancel.cancelled() => break,
            maybe_ctrl = control_rx.recv() => {
                let Some(msg) = maybe_ctrl else { break };
                msg
            }
            maybe_log = log_rx.recv(), if logs_open => {
                let Some(msg) = maybe_log else {
                    logs_open = false;
                    continue;
                };
                msg
            }
        };
        match tokio::time::timeout(write_timeout, write_frame(&mut send, &msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "session writer failed; closing session");
                session_cancel.cancel();
                break;
            }
            Err(_) => {
                tracing::warn!(
                    timeout_secs = write_timeout.as_secs(),
                    "session writer timed out; closing session"
                );
                session_cancel.cancel();
                break;
            }
        }
    }
    send
}

fn spawn_session_writer(
    send: iroh::endpoint::SendStream,
    control_rx: mpsc::Receiver<AgentMessage>,
    log_rx: mpsc::Receiver<AgentMessage>,
    session_cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut send = run_session_writer(
            send,
            control_rx,
            log_rx,
            WRITE_FRAME_TIMEOUT,
            session_cancel,
        )
        .await;
        let _ = send.finish();
    })
}

async fn write_session_handshake<W: AsyncWrite + Unpin + Send>(
    send: &mut W,
    state_dir: &Path,
    hello: &AgentMessage,
    write_timeout: Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(write_timeout, write_frame(send, &StreamKind::Control))
        .await
        .context("send stream discriminator timed out")?
        .context("send stream discriminator")?;
    // Replay durable completion reports before Hello so the server sees terminal outcomes
    // before deciding whether to re-dispatch a queued deploy or rollback.
    for pending in list_pending_reports(state_dir) {
        tokio::time::timeout(
            write_timeout,
            write_frame(send, &AgentMessage::PendingReport(pending)),
        )
        .await
        .context("replay pending report timed out")?
        .context("replay pending report")?;
    }
    tokio::time::timeout(write_timeout, write_frame(send, hello))
        .await
        .context("send Hello timed out")?
        .context("send Hello")?;
    Ok(())
}

async fn reap_abandoned_active_deployment(
    state_dir: &Path,
    state: &SharedState,
    only_if_matches: Option<u64>,
    now: i64,
) {
    let Some(rec) = state
        .take_active_if_matches(state_dir, only_if_matches)
        .await
    else {
        return;
    };
    if pending_report_path(state_dir, rec.deployment_id).exists() {
        return;
    }
    let (phase, recovery, quarantined) = if !rec.is_rollback
        && matches!(rec.last_phase, None | Some(DeployPhase::Realising))
    {
        (DeployPhase::FailedRealise, None, false)
    } else {
        let q = !rec.is_rollback && !rec.store_path.is_empty();
        if q && let Err(err) = record_rejected_closure(
            state_dir,
            RejectedClosureRecord {
                store_path: rec.store_path.clone(),
                deployment_id: rec.deployment_id,
                rejected_at: now,
                reason: "abandoned in flight".to_owned(),
                failed_stage: Some(FailedRollbackStage::AbandonedInFlight),
            },
        ) {
            tracing::warn!(
                deployment_id = rec.deployment_id,
                error = %format!("{err:#}"),
                "failed to persist rejected closure for abandoned switch"
            );
        }
        (
            DeployPhase::FailedRollback,
            Some(RecoverySummary {
                failed_stage: Some(FailedRollbackStage::AbandonedInFlight),
                detail: Some("deploy-switch exited without writing a completion report".to_owned()),
                ..RecoverySummary::default()
            }),
            q,
        )
    };
    let report = PhaseReport {
        deployment_id: rec.deployment_id,
        store_path: if rec.store_path.is_empty() {
            "unknown".to_owned()
        } else {
            rec.store_path
        },
        previous_path: rec.previous_path,
        phase,
        started_at: now,
        finished_at: Some(now),
        diff: None,
        recovery,
        quarantined,
    };
    if let Err(err) = write_pending_report(state_dir, &report) {
        tracing::error!(
            deployment_id = rec.deployment_id,
            error = %format!("{err:#}"),
            "failed to persist abandoned-switch report"
        );
    }
    let _ = state
        .send_control(AgentMessage::PendingReport(report))
        .await;
}

fn spawn_unit_exit_watcher<L: SwitchLauncher>(
    state_dir: PathBuf,
    state: Arc<SharedState>,
    launcher: Arc<L>,
    shutdown: CancellationToken,
    deployment_id: u64,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(RESYNC_POLL_INTERVAL) => {}
            }
            let matches = state
                .active_deployment
                .lock()
                .await
                .as_ref()
                .is_some_and(|rec| rec.deployment_id == deployment_id);
            if !matches {
                return;
            }
            if !launcher.is_active().await {
                reap_abandoned_active_deployment(
                    &state_dir,
                    &state,
                    Some(deployment_id),
                    jiff::Timestamp::now().as_second(),
                )
                .await;
                return;
            }
        }
    });
}

async fn build_hello(cfg: &DaemonConfig, conn: &Connection, state: &SharedState) -> AgentMessage {
    let active_deployment_id = state
        .active_deployment
        .lock()
        .await
        .as_ref()
        .map(|rec| rec.deployment_id);
    AgentMessage::Hello {
        host: cfg.host.clone(),
        current_system: read_system_link("/run/current-system"),
        booted_system: read_system_link("/run/booted-system"),
        active_deployment_id,
        path_kind: connection_path_kind(conn),
    }
}

async fn run_session<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: Connection,
    state: &Arc<SharedState>,
    proxy: &CacheProxyHandle,
    launcher: &Arc<L>,
    shutdown: &CancellationToken,
    handshake_ok: &mut bool,
) -> anyhow::Result<()> {
    let session_cancel = shutdown.child_token();
    let mut writer_task: Option<tokio::task::JoinHandle<()>> = None;
    let res = async {
        let (mut send, mut recv) = tokio::select! {
            () = session_cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(OPEN_BI_TIMEOUT, conn.open_bi()) => {
                res.context("open control bi-stream timed out")?
                    .context("open control bi-stream")?
            }
        };

        let (control_tx, control_rx) = mpsc::channel::<AgentMessage>(CONTROL_OUTBOX_CAPACITY);
        let (log_tx, log_rx) = mpsc::channel::<AgentMessage>(LOG_OUTBOX_CAPACITY);

        let hello = build_hello(cfg, &conn, state).await;
        write_session_handshake(&mut send, &cfg.state_dir, &hello, HANDSHAKE_WRITE_TIMEOUT)
            .await?;

        *handshake_ok = true;
        state.conn_tx.send_replace(Some(conn.clone()));
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });
        writer_task = Some(spawn_session_writer(
            send,
            control_rx,
            log_rx,
            session_cancel.clone(),
        ));

        loop {
            tokio::select! {
                () = session_cancel.cancelled() => break Ok(()),
                frame = read_frame::<_, ServerMessage>(&mut recv) => match frame {
                    Ok(Some(msg)) => {
                        handle_server_msg(cfg, &conn, state, proxy, launcher, &session_cancel, msg).await;
                    }
                    Ok(None) => break Ok(()),
                    Err(err) => break Err(err.into()),
                }
            }
        }
    }
    .await;

    session_cancel.cancel();
    if let Some(task) = writer_task {
        task.abort();
    }
    *state.outbox.lock().await = None;
    state.conn_tx.send_replace(None);
    state.verify_waiters.lock().await.clear();
    state.ack_waiters.lock().await.clear();
    res
}

fn schedule_resync<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: &Connection,
    state: &Arc<SharedState>,
    launcher: &Arc<L>,
    session_cancel: &CancellationToken,
) {
    state.resync_pending.store(true, Ordering::Release);
    if state
        .resync_watcher_active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let cfg = cfg.clone();
    let conn = conn.clone();
    let state = Arc::clone(state);
    let launcher = Arc::clone(launcher);
    let cancel = session_cancel.clone();
    tokio::spawn(async move {
        loop {
            while launcher.is_active().await {
                tokio::select! {
                    () = cancel.cancelled() => {
                        state.resync_watcher_active.store(false, Ordering::Release);
                        return;
                    }
                    () = tokio::time::sleep(RESYNC_POLL_INTERVAL) => {}
                }
            }
            if state.resync_pending.swap(false, Ordering::AcqRel) {
                let hello = build_hello(&cfg, &conn, &state).await;
                if !state.send_control(hello).await {
                    cancel.cancel();
                    state.resync_watcher_active.store(false, Ordering::Release);
                    return;
                }
            }
            state.resync_watcher_active.store(false, Ordering::Release);
            if !state.resync_pending.load(Ordering::Acquire) {
                return;
            }
            if state
                .resync_watcher_active
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
        }
    });
}

async fn replay_if_pending_report(
    cfg: &DaemonConfig,
    state: &SharedState,
    deployment_id: u64,
) -> bool {
    if !pending_report_path(&cfg.state_dir, deployment_id).exists() {
        return false;
    }
    tracing::info!(
        deployment_id,
        "skipping command because local pending report already exists"
    );
    if let Some(pending) = read_pending_report(&cfg.state_dir, deployment_id) {
        let _ = state
            .send_control(AgentMessage::PendingReport(pending))
            .await;
    }
    true
}

async fn persist_and_send_report(
    cfg: &DaemonConfig,
    state: &SharedState,
    report: PhaseReport,
    label: &str,
) {
    if let Err(err) = write_pending_report(&cfg.state_dir, &report) {
        tracing::error!(
            deployment_id = report.deployment_id,
            error = %format!("{err:#}"),
            "failed to persist {label} report"
        );
    }
    let _ = state
        .send_control(AgentMessage::PendingReport(report))
        .await;
}

async fn reject_if_quarantined(
    cfg: &DaemonConfig,
    state: &SharedState,
    deploy: &DeployCommand,
    current: Option<&str>,
    now: i64,
) -> bool {
    if deploy.force {
        return false;
    }
    let Some(rej) = find_rejected_closure(&cfg.state_dir, &deploy.store_path, now) else {
        return false;
    };
    let report = PhaseReport {
        deployment_id: deploy.deployment_id,
        store_path: deploy.store_path.clone(),
        previous_path: current.map(str::to_owned),
        phase: DeployPhase::RejectedByAgent,
        started_at: now,
        finished_at: Some(now),
        diff: None,
        recovery: Some(RecoverySummary {
            failed_stage: rej.failed_stage,
            detail: Some(format!(
                "closure rejected after prior failure in deployment #{}: {}",
                rej.deployment_id, rej.reason
            )),
            ..RecoverySummary::default()
        }),
        quarantined: true,
    };
    persist_and_send_report(cfg, state, report, "rejected-by-agent").await;
    true
}

async fn complete_if_already_current(
    cfg: &DaemonConfig,
    state: &SharedState,
    deploy: &DeployCommand,
    current: Option<&str>,
    now: i64,
) -> bool {
    if deploy.force || current != Some(deploy.store_path.as_str()) {
        return false;
    }
    if let Err(err) = clear_rejected_closure(&cfg.state_dir, &deploy.store_path, now) {
        tracing::warn!(
            deployment_id = deploy.deployment_id,
            error = %format!("{err:#}"),
            "failed to clear rejected closure on already-current deploy"
        );
    }
    let report = PhaseReport {
        deployment_id: deploy.deployment_id,
        store_path: deploy.store_path.clone(),
        previous_path: current.map(str::to_owned),
        phase: DeployPhase::Succeeded,
        started_at: now,
        finished_at: Some(now),
        diff: None,
        recovery: None,
        quarantined: false,
    };
    persist_and_send_report(cfg, state, report, "already-current").await;
    true
}

async fn handle_deploy_cmd<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: &Connection,
    state: &Arc<SharedState>,
    proxy: &CacheProxyHandle,
    launcher: &Arc<L>,
    session_cancel: &CancellationToken,
    deploy: DeployCommand,
) {
    if replay_if_pending_report(cfg, state, deploy.deployment_id).await {
        return;
    }
    if launcher.is_active().await {
        tracing::info!(
            deployment_id = deploy.deployment_id,
            "deferring deploy command while deploy-switch is active"
        );
        schedule_resync(cfg, conn, state, launcher, session_cancel);
        return;
    }
    let current = read_system_link("/run/current-system");
    if !is_safe_store_path(&deploy.store_path) {
        tracing::error!(
            deployment_id = deploy.deployment_id,
            store_path = %deploy.store_path,
            "rejecting deploy command with unsafe store path"
        );
        report_launch_failure(
            cfg,
            state,
            deploy.deployment_id,
            deploy.store_path,
            current,
            DeployPhase::FailedSwitch,
        )
        .await;
        return;
    }
    let now = jiff::Timestamp::now().as_second();
    if reject_if_quarantined(cfg, state, &deploy, current.as_deref(), now).await {
        return;
    }
    if complete_if_already_current(cfg, state, &deploy, current.as_deref(), now).await {
        return;
    }
    let prio = if connection_path_kind(conn) == PathKind::Direct {
        PathKind::Direct.cache_priority()
    } else {
        proxy.current_priority()
    };
    state
        .set_active_deployment(
            &cfg.state_dir,
            ActiveDeploymentRecord {
                deployment_id: deploy.deployment_id,
                store_path: deploy.store_path.clone(),
                previous_path: current.clone(),
                is_rollback: false,
                last_phase: None,
            },
        )
        .await;
    if let Err(err) = launcher
        .launch_deploy(cfg, &deploy, &proxy.url(), prio)
        .await
    {
        state
            .clear_active_deployment(&cfg.state_dir, Some(deploy.deployment_id))
            .await;
        tracing::error!(
            deployment_id = deploy.deployment_id,
            error = %format!("{err:#}"),
            "failed to launch deploy-switch"
        );
        report_launch_failure(
            cfg,
            state,
            deploy.deployment_id,
            deploy.store_path,
            current,
            DeployPhase::FailedSwitch,
        )
        .await;
    } else {
        spawn_unit_exit_watcher(
            cfg.state_dir.clone(),
            Arc::clone(state),
            Arc::clone(launcher),
            session_cancel.clone(),
            deploy.deployment_id,
        );
    }
}

async fn handle_rollback_cmd<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: &Connection,
    state: &Arc<SharedState>,
    launcher: &Arc<L>,
    session_cancel: &CancellationToken,
    deployment_id: u64,
) {
    if replay_if_pending_report(cfg, state, deployment_id).await {
        return;
    }
    if launcher.is_active().await {
        tracing::info!(
            deployment_id,
            "deferring rollback while deploy-switch is active"
        );
        schedule_resync(cfg, conn, state, launcher, session_cancel);
        return;
    }
    let current = read_system_link("/run/current-system");
    state
        .set_active_deployment(
            &cfg.state_dir,
            ActiveDeploymentRecord {
                deployment_id,
                store_path: String::new(),
                previous_path: current.clone(),
                is_rollback: true,
                last_phase: None,
            },
        )
        .await;
    if let Err(err) = launcher.launch_rollback(cfg, deployment_id).await {
        state
            .clear_active_deployment(&cfg.state_dir, Some(deployment_id))
            .await;
        tracing::error!(
            deployment_id,
            error = %format!("{err:#}"),
            "failed to launch rollback switch"
        );
        let store_path = current.clone().unwrap_or_else(|| "unknown".to_owned());
        report_launch_failure(
            cfg,
            state,
            deployment_id,
            store_path,
            current,
            DeployPhase::FailedRollback,
        )
        .await;
    } else {
        spawn_unit_exit_watcher(
            cfg.state_dir.clone(),
            Arc::clone(state),
            Arc::clone(launcher),
            session_cancel.clone(),
            deployment_id,
        );
    }
}

async fn handle_server_msg<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: &Connection,
    state: &Arc<SharedState>,
    proxy: &CacheProxyHandle,
    launcher: &Arc<L>,
    session_cancel: &CancellationToken,
    msg: ServerMessage,
) {
    match msg {
        ServerMessage::Heartbeat { nonce } => {
            let path_kind = connection_path_kind(conn);
            let _ = state
                .send_control(AgentMessage::HeartbeatAck { nonce, path_kind })
                .await;
        }
        ServerMessage::VerifyAck { nonce } => {
            let waiter = state.verify_waiters.lock().await.remove(&nonce);
            if let Some(tx) = waiter {
                let _ = tx.send(());
            }
        }
        ServerMessage::AckReport { deployment_id } => {
            remove_pending_report(&cfg.state_dir, deployment_id);
            let waiter = state.ack_waiters.lock().await.remove(&deployment_id);
            if let Some(tx) = waiter {
                let _ = tx.send(());
            }
        }
        ServerMessage::Deploy(deploy) => {
            handle_deploy_cmd(cfg, conn, state, proxy, launcher, session_cancel, deploy).await;
        }
        ServerMessage::Rollback { deployment_id } => {
            handle_rollback_cmd(cfg, conn, state, launcher, session_cancel, deployment_id).await;
        }
    }
}

fn spawn_worker_accept_loop(
    worker_listener: UnixListener,
    worker_state: Arc<SharedState>,
    worker_state_dir: PathBuf,
    expected_uid: u32,
    worker_stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let worker_permits = Arc::new(Semaphore::new(MAX_WORKER_CONNS));
    let tracker = TaskTracker::new();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = worker_stop.cancelled() => break,
                accepted = worker_listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&worker_permits).try_acquire_owned() else {
                            tracing::warn!("dropping worker connection: concurrency limit reached");
                            continue;
                        };
                        let st = Arc::clone(&worker_state);
                        let dir = worker_state_dir.clone();
                        tracker.spawn(async move {
                            let _permit = permit;
                            handle_worker_conn(stream, st, dir, expected_uid).await;
                        });
                    }
                    Err(err) => tracing::warn!(error = %err, "worker socket accept failed"),
                }
            }
        }
        tracker.close();
        let _ = tokio::time::timeout(WORKER_SHUTDOWN_TIMEOUT, tracker.wait()).await;
    })
}

fn register_mdns(cfg: &DaemonConfig, endpoint: &Endpoint) {
    if cfg.mdns != MdnsMode::Enabled {
        return;
    }
    match MdnsAddressLookup::builder().build(endpoint.id()) {
        Ok(mdns) => {
            if let Ok(services) = endpoint.address_lookup() {
                services.add(mdns);
            }
        }
        Err(err) => tracing::warn!(error = %err, "mDNS address lookup unavailable"),
    }
}

async fn connect_and_run_once<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    endpoint: &Endpoint,
    state: &Arc<SharedState>,
    proxy: &CacheProxyHandle,
    launcher: &Arc<L>,
    shutdown: &CancellationToken,
    backoff: &mut Duration,
) {
    let addr = target_endpoint_addr(cfg);
    let connect_res = tokio::select! {
        () = shutdown.cancelled() => return,
        res = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(addr, DEPLOY_ALPN)) => res,
    };
    match connect_res {
        Ok(Ok(conn)) => {
            tracing::info!(
                path = connection_path_kind(&conn).as_str(),
                "connected to deploy-server"
            );
            let mut handshake_ok = false;
            if let Err(err) = run_session(
                cfg,
                conn,
                state,
                proxy,
                launcher,
                shutdown,
                &mut handshake_ok,
            )
            .await
            {
                tracing::warn!(error = %format!("{err:#}"), "session ended with error");
            }
            if handshake_ok {
                *backoff = INITIAL_BACKOFF;
            }
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, backoff_secs = backoff.as_secs(), "connect failed");
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = CONNECT_TIMEOUT.as_secs(),
                backoff_secs = backoff.as_secs(),
                "connect timed out"
            );
        }
    }
}

/// Run the `deploy-agent` daemon using an already-bound Iroh `endpoint`.
///
/// # Errors
/// Returns an error if creating `state_dir`, reading uid, binding the worker socket,
/// or binding the loopback cache proxy fails.
pub async fn run_agent_with_endpoint<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    endpoint: Endpoint,
    launcher: L,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(&cfg.state_dir)
        .with_context(|| format!("create state dir {}", cfg.state_dir.display()))?;
    let expected_uid = own_uid()?;
    let active_at_boot = read_active_deployment(&cfg.state_dir);
    let unit_active_at_boot = launcher.is_active().await;

    register_mdns(cfg, &endpoint);

    let launcher = Arc::new(launcher);
    let state = Arc::new(SharedState::new(active_at_boot));
    let proxy = start_cache_proxy(state.conn_tx.subscribe(), shutdown.clone()).await?;
    let (worker_listener, worker_socket_id) = bind_worker_socket(&cfg.worker_socket)?;
    let worker_task = spawn_worker_accept_loop(
        worker_listener,
        Arc::clone(&state),
        cfg.state_dir.clone(),
        expected_uid,
        shutdown.clone(),
    );

    let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]);
    if !unit_active_at_boot {
        reap_abandoned_active_deployment(
            &cfg.state_dir,
            &state,
            None,
            jiff::Timestamp::now().as_second(),
        )
        .await;
    }
    tracing::info!(
        host = %cfg.host,
        endpoint_id = %endpoint.id(),
        server_id = %cfg.server_endpoint_id,
        cache_proxy = %proxy.url(),
        "deploy-agent ready"
    );

    let mut backoff = INITIAL_BACKOFF;
    while !shutdown.is_cancelled() {
        connect_and_run_once(
            cfg,
            &endpoint,
            &state,
            &proxy,
            &launcher,
            &shutdown,
            &mut backoff,
        )
        .await;
        if shutdown.is_cancelled() {
            break;
        }
        let has_active = state.active_deployment.lock().await.is_some();
        let sleep_for = if has_active {
            backoff.min(ACTIVE_MAX_BACKOFF)
        } else {
            backoff
        };
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = tokio::time::sleep(sleep_for) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    let _ = tokio::time::timeout(
        WORKER_SHUTDOWN_TIMEOUT + Duration::from_secs(1),
        worker_task,
    )
    .await;
    remove_socket_if_matches(&cfg.worker_socket, worker_socket_id);
    let mut proxy_task = proxy.task;
    if tokio::time::timeout(PROXY_SHUTDOWN_TIMEOUT, &mut proxy_task)
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for cache proxy shutdown; aborting");
        proxy_task.abort();
    }
    endpoint.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report(deployment_id: u64, phase: DeployPhase) -> PhaseReport {
        PhaseReport {
            deployment_id,
            store_path: "/nix/store/next".to_owned(),
            previous_path: Some("/nix/store/prev".to_owned()),
            phase,
            started_at: 100,
            finished_at: phase.is_terminal().then_some(110),
            diff: None,
            recovery: None,
            quarantined: false,
        }
    }

    #[tokio::test]
    async fn active_deployment_persists_and_checks_matching_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = SharedState::new(None);
        let rec = ActiveDeploymentRecord {
            deployment_id: 42,
            store_path: "/nix/store/next".to_owned(),
            previous_path: Some("/nix/store/prev".to_owned()),
            is_rollback: false,
            last_phase: Some(DeployPhase::Realising),
        };
        state.set_active_deployment(tmp.path(), rec.clone()).await;
        assert_eq!(read_active_deployment(tmp.path()), Some(rec.clone()));

        // PhaseUpdate preserves store_path and previous_path while updating last_phase.
        state
            .update_active_phase(tmp.path(), &sample_report(42, DeployPhase::Switching))
            .await;
        let updated = read_active_deployment(tmp.path()).expect("updated");
        assert_eq!(updated.store_path, "/nix/store/next");
        assert_eq!(updated.last_phase, Some(DeployPhase::Switching));

        // Mismatched terminal ID must not clear deployment 42.
        state.clear_active_deployment(tmp.path(), Some(41)).await;
        assert_eq!(
            read_active_deployment(tmp.path()).map(|r| r.deployment_id),
            Some(42)
        );
        assert_eq!(
            state
                .active_deployment
                .lock()
                .await
                .as_ref()
                .map(|r| r.deployment_id),
            Some(42)
        );

        state.clear_active_deployment(tmp.path(), Some(42)).await;
        assert_eq!(read_active_deployment(tmp.path()), None);
        assert_eq!(*state.active_deployment.lock().await, None);
    }

    #[tokio::test]
    async fn control_outbox_succeeds_when_log_outbox_is_full() {
        let state = SharedState::new(None);
        let (control_tx, mut control_rx) = mpsc::channel(2);
        let (log_tx, _log_rx) = mpsc::channel(1);
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });

        assert!(
            state
                .try_send_log(AgentMessage::LogChunk(deploy_protocol::LogChunk {
                    deployment_id: 1,
                    seq: 0,
                    text: "first".to_owned(),
                }))
                .await
        );
        // Second log drops without blocking when full.
        assert!(
            !state
                .try_send_log(AgentMessage::LogChunk(deploy_protocol::LogChunk {
                    deployment_id: 1,
                    seq: 1,
                    text: "dropped".to_owned(),
                }))
                .await
        );
        assert!(
            state
                .send_control(AgentMessage::HeartbeatAck {
                    nonce: 9,
                    path_kind: PathKind::Direct,
                })
                .await
        );
        assert!(matches!(
            control_rx.recv().await,
            Some(AgentMessage::HeartbeatAck { nonce: 9, .. })
        ));
    }

    #[tokio::test]
    async fn final_report_and_terminal_phase_update_isolate_ids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(SharedState::new(Some(ActiveDeploymentRecord {
            deployment_id: 10,
            store_path: "/nix/store/active".to_owned(),
            previous_path: None,
            is_rollback: false,
            last_phase: Some(DeployPhase::Switching),
        })));
        let sock = tmp.path().join("sub").join("worker.sock");
        let (listener, sock_id) = bind_worker_socket(&sock).expect("bind worker socket");
        let mode = std::fs::metadata(sock.parent().expect("parent"))
            .expect("stat parent")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let sock_mode = std::fs::symlink_metadata(&sock)
            .expect("stat socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600);
        let uid = own_uid().expect("uid");

        let st = Arc::clone(&state);
        let dir = tmp.path().to_path_buf();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            handle_worker_conn(stream, st, dir, uid).await;
        });

        let mut client = UnixStream::connect(&sock).await.expect("connect");
        write_frame(
            &mut client,
            &WorkerMessage::PhaseUpdate(sample_report(9, DeployPhase::Succeeded)),
        )
        .await
        .expect("write phase");
        let reply: WorkerReply = read_frame(&mut client).await.expect("read").expect("reply");
        assert_eq!(reply, WorkerReply::Ok);
        server_task.await.expect("server");
        // Terminal report for deployment 9 must not clear active deployment 10.
        assert_eq!(
            state
                .active_deployment
                .lock()
                .await
                .as_ref()
                .map(|r| r.deployment_id),
            Some(10)
        );

        // Replacing the socket path atomically (before the old inode is freed) guarantees a
        // distinct (dev, ino) so remove_socket_if_matches must leave the replacement intact.
        let replacement = tmp.path().join("replacement");
        std::fs::write(&replacement, b"new-instance").expect("create replacement");
        std::fs::rename(&replacement, &sock).expect("replace socket");
        remove_socket_if_matches(&sock, sock_id);
        assert!(sock.exists());
    }

    #[tokio::test]
    async fn verify_connectivity_and_final_report_return_false_on_disconnect() {
        let state = Arc::new(SharedState::new(None));
        let (control_tx, mut control_rx) = mpsc::channel(4);
        let (log_tx, _log_rx) = mpsc::channel(1);
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });

        let st = Arc::clone(&state);
        let verify_task =
            tokio::spawn(async move { st.verify_connectivity(Duration::from_secs(5)).await });
        let msg = control_rx.recv().await.expect("VerifyRequest");
        assert!(matches!(msg, AgentMessage::VerifyRequest { .. }));
        // Simulate run_session disconnect clearing waiters.
        state.verify_waiters.lock().await.clear();
        assert!(!verify_task.await.expect("verify task"));

        let tmp = tempfile::tempdir().expect("tempdir");
        let st = Arc::clone(&state);
        let dir = tmp.path().to_path_buf();
        let report_task = tokio::spawn(async move {
            handle_final_report(&st, &dir, sample_report(77, DeployPhase::Succeeded)).await
        });
        let msg = control_rx.recv().await.expect("PendingReport");
        assert!(matches!(msg, AgentMessage::PendingReport(_)));
        state.ack_waiters.lock().await.clear();
        assert_eq!(
            report_task.await.expect("report task"),
            Some(WorkerReply::Ok)
        );
    }

    #[tokio::test]
    async fn handshake_replays_pending_reports_before_hello() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pending = sample_report(55, DeployPhase::RolledBack);
        write_pending_report(tmp.path(), &pending).expect("write pending");
        let hello = AgentMessage::Hello {
            host: "nephele".to_owned(),
            current_system: None,
            booted_system: None,
            active_deployment_id: None,
            path_kind: PathKind::Direct,
        };
        let (mut client, mut server) = tokio::io::duplex(8192);
        write_session_handshake(&mut client, tmp.path(), &hello, Duration::from_secs(5))
            .await
            .expect("handshake");

        let kind: StreamKind = read_frame(&mut server).await.expect("read").expect("kind");
        assert_eq!(kind, StreamKind::Control);
        let first: AgentMessage = read_frame(&mut server).await.expect("read").expect("first");
        assert_eq!(first, AgentMessage::PendingReport(pending));
        let second: AgentMessage = read_frame(&mut server)
            .await
            .expect("read")
            .expect("second");
        assert_eq!(second, hello);
    }

    #[tokio::test]
    async fn session_writer_cancels_session_on_write_timeout() {
        let (client, _server) = tokio::io::duplex(16);
        let (control_tx, control_rx) = mpsc::channel(4);
        let (_log_tx, log_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let writer = tokio::spawn(run_session_writer(
            client,
            control_rx,
            log_rx,
            Duration::from_millis(80),
            cancel.clone(),
        ));
        // Payload far exceeds the 16-byte duplex buffer with nobody reading, forcing a write stall.
        control_tx
            .send(AgentMessage::Hello {
                host: "x".repeat(200),
                current_system: None,
                booted_system: None,
                active_deployment_id: None,
                path_kind: PathKind::Direct,
            })
            .await
            .expect("send hello");
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("write timeout must cancel session");
        let _ = writer.await;
    }

    #[tokio::test]
    async fn log_chunk_returns_dropped_when_offline_or_full() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(SharedState::new(None));
        let (listener, _) =
            bind_worker_socket(&tmp.path().join("worker.sock")).expect("bind worker socket");
        let uid = own_uid().expect("uid");
        let st = Arc::clone(&state);
        let dir = tmp.path().to_path_buf();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            handle_worker_conn(stream, st, dir, uid).await;
        });

        let mut client = UnixStream::connect(tmp.path().join("worker.sock"))
            .await
            .expect("connect");
        write_frame(
            &mut client,
            &WorkerMessage::LogChunk(deploy_protocol::LogChunk {
                deployment_id: 1,
                seq: 0,
                text: "offline\n".to_owned(),
            }),
        )
        .await
        .expect("write chunk");
        let reply: WorkerReply = read_frame(&mut client).await.expect("read").expect("reply");
        assert_eq!(reply, WorkerReply::Dropped);
        srv.await.expect("srv");
    }

    #[tokio::test]
    async fn replay_if_pending_report_resends_and_skips() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pending = sample_report(88, DeployPhase::RolledBack);
        write_pending_report(tmp.path(), &pending).expect("write pending");
        let (_, server_id) = deploy_protocol::keys::generate_keypair();
        let cfg = DaemonConfig {
            host: "nephele".to_owned(),
            server_endpoint_id: server_id,
            state_dir: tmp.path().to_path_buf(),
            worker_socket: tmp.path().join("worker.sock"),
            policy: SwitchPolicy {
                role: HostRole::Agent,
                rollback: RollbackMode::Enabled,
                confirm_timeout_secs: 10,
                critical_units: Vec::new(),
                inhibit_sleep: SleepInhibit::Disabled,
            },
            server_addr_hints: Vec::new(),
            mdns: MdnsMode::Disabled,
        };
        let state = SharedState::new(None);
        let (control_tx, mut control_rx) = mpsc::channel(4);
        let (log_tx, _log_rx) = mpsc::channel(1);
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });

        assert!(replay_if_pending_report(&cfg, &state, 88).await);
        assert_eq!(
            control_rx.recv().await,
            Some(AgentMessage::PendingReport(pending))
        );
        assert!(!replay_if_pending_report(&cfg, &state, 89).await);
    }

    #[tokio::test]
    async fn rejected_closure_blocks_deploy_unless_forced() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_, server_id) = deploy_protocol::keys::generate_keypair();
        let cfg = DaemonConfig {
            host: "nephele".to_owned(),
            server_endpoint_id: server_id,
            state_dir: tmp.path().to_path_buf(),
            worker_socket: tmp.path().join("worker.sock"),
            policy: SwitchPolicy {
                role: HostRole::Agent,
                rollback: RollbackMode::Enabled,
                confirm_timeout_secs: 10,
                critical_units: Vec::new(),
                inhibit_sleep: SleepInhibit::Disabled,
            },
            server_addr_hints: Vec::new(),
            mdns: MdnsMode::Disabled,
        };
        let state = SharedState::new(None);
        let (control_tx, mut control_rx) = mpsc::channel(4);
        let (log_tx, _log_rx) = mpsc::channel(1);
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });

        let bad_path = "/nix/store/bad-nixos-system";
        let now = 1_700_000_000_i64;
        record_rejected_closure(
            tmp.path(),
            RejectedClosureRecord {
                store_path: bad_path.to_owned(),
                deployment_id: 12,
                rejected_at: now,
                reason: "rollback failed".to_owned(),
                failed_stage: Some(FailedRollbackStage::StateRecoveryDisabled),
            },
        )
        .expect("record rejection");

        let normal = DeployCommand {
            deployment_id: 13,
            store_path: bad_path.to_owned(),
            build_id: None,
            force: false,
        };
        assert!(reject_if_quarantined(&cfg, &state, &normal, None, now).await);
        match control_rx.recv().await {
            Some(AgentMessage::PendingReport(report)) => {
                assert_eq!(report.phase, DeployPhase::RejectedByAgent);
                assert!(report.quarantined);
            }
            other => panic!("expected RejectedByAgent pending report, got {other:?}"),
        }

        let forced = DeployCommand {
            force: true,
            ..normal
        };
        assert!(!reject_if_quarantined(&cfg, &state, &forced, None, now).await);
    }

    #[tokio::test]
    async fn reap_abandoned_active_deployment_classifies_phase_and_quarantine() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = SharedState::new(Some(ActiveDeploymentRecord {
            deployment_id: 31,
            store_path: "/nix/store/realise-crash".to_owned(),
            previous_path: None,
            is_rollback: false,
            last_phase: Some(DeployPhase::Realising),
        }));
        let (control_tx, mut control_rx) = mpsc::channel(4);
        let (log_tx, _log_rx) = mpsc::channel(1);
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });

        reap_abandoned_active_deployment(tmp.path(), &state, None, 1_700_000_000).await;
        match control_rx.recv().await {
            Some(AgentMessage::PendingReport(report)) => {
                assert_eq!(report.phase, DeployPhase::FailedRealise);
                assert!(!report.quarantined);
            }
            other => panic!("expected FailedRealise report, got {other:?}"),
        }
        assert!(
            find_rejected_closure(tmp.path(), "/nix/store/realise-crash", 1_700_000_000).is_none()
        );

        state
            .set_active_deployment(
                tmp.path(),
                ActiveDeploymentRecord {
                    deployment_id: 32,
                    store_path: "/nix/store/switch-crash".to_owned(),
                    previous_path: Some("/nix/store/prev".to_owned()),
                    is_rollback: false,
                    last_phase: Some(DeployPhase::Switching),
                },
            )
            .await;
        reap_abandoned_active_deployment(tmp.path(), &state, Some(32), 1_700_000_010).await;
        match control_rx.recv().await {
            Some(AgentMessage::PendingReport(report)) => {
                assert_eq!(report.phase, DeployPhase::FailedRollback);
                assert!(report.quarantined);
                assert_eq!(
                    report.recovery.and_then(|r| r.failed_stage),
                    Some(FailedRollbackStage::AbandonedInFlight)
                );
            }
            other => panic!("expected FailedRollback report, got {other:?}"),
        }
        assert!(
            find_rejected_closure(tmp.path(), "/nix/store/switch-crash", 1_700_000_010).is_some()
        );
    }

    struct InactiveLauncher;

    impl SwitchLauncher for InactiveLauncher {
        fn is_active(&self) -> impl Future<Output = bool> + Send {
            std::future::ready(false)
        }

        fn launch_deploy(
            &self,
            _cfg: &DaemonConfig,
            _cmd: &DeployCommand,
            _cache_proxy_url: &str,
            _cache_priority: u16,
        ) -> impl Future<Output = anyhow::Result<()>> + Send {
            std::future::ready(Ok(()))
        }

        fn launch_rollback(
            &self,
            _cfg: &DaemonConfig,
            _deployment_id: u64,
        ) -> impl Future<Output = anyhow::Result<()>> + Send {
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn unit_exit_watcher_reaps_inactive_switch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(SharedState::new(Some(ActiveDeploymentRecord {
            deployment_id: 44,
            store_path: "/nix/store/vanished".to_owned(),
            previous_path: None,
            is_rollback: false,
            last_phase: Some(DeployPhase::Switching),
        })));
        let (control_tx, mut control_rx) = mpsc::channel(4);
        let (log_tx, _log_rx) = mpsc::channel(1);
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });
        let cancel = CancellationToken::new();
        spawn_unit_exit_watcher(
            tmp.path().to_path_buf(),
            Arc::clone(&state),
            Arc::new(InactiveLauncher),
            cancel.clone(),
            44,
        );
        let msg = tokio::time::timeout(Duration::from_secs(3), control_rx.recv())
            .await
            .expect("watcher timeout")
            .expect("report");
        assert!(matches!(
            msg,
            AgentMessage::PendingReport(PhaseReport {
                deployment_id: 44,
                phase: DeployPhase::FailedRollback,
                quarantined: true,
                ..
            })
        ));
        cancel.cancel();
    }
}
