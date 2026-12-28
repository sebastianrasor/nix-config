//! Persistent `deploy-agent` daemon connecting to `deploy-server` over Iroh.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context;
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{
    AgentMessage, DEPLOY_ALPN, DeployCommand, DeployPhase, PathKind, PhaseReport, ServerMessage,
    StreamKind, WorkerMessage, WorkerReply,
};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::cache_proxy::{CacheProxyHandle, connection_path_kind, start_cache_proxy};
use crate::state::{
    list_pending_reports, read_active_deployment, read_system_link, remove_active_deployment,
    remove_pending_report, write_active_deployment, write_pending_report,
};
use crate::switch::{HostRole, RollbackMode, SleepInhibit, SwitchPolicy};

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const ACTIVE_MAX_BACKOFF: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PROXY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const WORKER_IO_TIMEOUT: Duration = Duration::from_secs(10);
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
    }
    args
}

impl SystemdSwitchLauncher {
    fn base_args(
        cfg: &DaemonConfig,
        deployment_id: u64,
        store_path: &str,
        rollback_only: bool,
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
        ));
        Ok(cmd)
    }

    async fn run_cmd(mut cmd: Command) -> anyhow::Result<()> {
        let status = cmd
            .stdin(Stdio::null())
            .status()
            .await
            .context("spawn systemd-run")?;
        anyhow::ensure!(status.success(), "systemd-run exited with {status}");
        Ok(())
    }
}

impl SwitchLauncher for SystemdSwitchLauncher {
    async fn is_active(&self) -> bool {
        let Ok(out) = Command::new("systemctl")
            .args(["is-active", &format!("{SWITCH_UNIT}.service")])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await
        else {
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
        let mut cmd = Self::base_args(cfg, deploy.deployment_id, &deploy.store_path, false)?;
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
        let cmd = Self::base_args(cfg, deployment_id, "", true)?;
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
    active_deployment: Mutex<Option<u64>>,
    next_nonce: AtomicU64,
}

impl SharedState {
    fn new(initial_active: Option<u64>) -> Self {
        let (conn_tx, _) = watch::channel(None);
        Self {
            conn_tx,
            outbox: Mutex::new(None),
            verify_waiters: Mutex::new(HashMap::new()),
            ack_waiters: Mutex::new(HashMap::new()),
            active_deployment: Mutex::new(initial_active),
            next_nonce: AtomicU64::new(1),
        }
    }

    async fn set_active_deployment(&self, state_dir: &Path, deployment_id: u64) {
        let mut guard = self.active_deployment.lock().await;
        if let Err(err) = write_active_deployment(state_dir, deployment_id) {
            tracing::warn!(
                deployment_id,
                error = %format!("{err:#}"),
                "failed to persist active-deployment.json"
            );
        }
        *guard = Some(deployment_id);
    }

    async fn clear_active_deployment(&self, state_dir: &Path, only_if_matches: Option<u64>) {
        let mut guard = self.active_deployment.lock().await;
        if only_if_matches.is_none_or(|id| *guard == Some(id)) {
            remove_active_deployment(state_dir);
            *guard = None;
        }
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
        let ok = tokio::time::timeout(timeout, rx).await.is_ok();
        self.verify_waiters.lock().await.remove(&nonce);
        ok
    }
}

fn own_uid() -> anyhow::Result<u32> {
    std::fs::metadata("/proc/self")
        .context("stat /proc/self")
        .map(|m| m.uid())
}

fn bind_worker_socket(path: &Path) -> anyhow::Result<UnixListener> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("create worker socket dir {}", parent.display()))?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)
        .with_context(|| format!("bind worker socket {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", path.display()))?;
    Ok(listener)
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
                state
                    .set_active_deployment(&state_dir, report.deployment_id)
                    .await;
            }
            let _ = state.send_control(AgentMessage::PhaseUpdate(report)).await;
            Some(WorkerReply::Ok)
        }
        WorkerMessage::LogChunk(chunk) => {
            let _ = state.try_send_log(AgentMessage::LogChunk(chunk)).await;
            Some(WorkerReply::Ok)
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
    state.clear_active_deployment(state_dir, Some(dep_id)).await;

    let (tx, rx) = oneshot::channel();
    state.ack_waiters.lock().await.insert(dep_id, tx);
    let sent = state
        .send_control(AgentMessage::PendingReport(report))
        .await;
    let acked = sent
        && tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .is_ok();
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

fn spawn_session_writer(
    mut send: iroh::endpoint::SendStream,
    mut control_rx: mpsc::Receiver<AgentMessage>,
    mut log_rx: mpsc::Receiver<AgentMessage>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut logs_open = true;
        loop {
            let msg = tokio::select! {
                biased;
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
            if write_frame(&mut send, &msg).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    })
}

async fn run_session<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: Connection,
    state: &Arc<SharedState>,
    proxy: &CacheProxyHandle,
    launcher: &L,
    shutdown: &CancellationToken,
    handshake_ok: &mut bool,
) -> anyhow::Result<()> {
    let mut writer_task: Option<tokio::task::JoinHandle<()>> = None;
    let res = async {
        let (mut send, mut recv) = conn.open_bi().await.context("open control bi-stream")?;
        write_frame(&mut send, &StreamKind::Control)
            .await
            .context("send stream discriminator")?;

        let (control_tx, control_rx) = mpsc::channel::<AgentMessage>(CONTROL_OUTBOX_CAPACITY);
        let (log_tx, log_rx) = mpsc::channel::<AgentMessage>(LOG_OUTBOX_CAPACITY);

        let path_kind = connection_path_kind(&conn);
        let active_deployment_id = *state.active_deployment.lock().await;
        let hello = AgentMessage::Hello {
            host: cfg.host.clone(),
            current_system: read_system_link("/run/current-system"),
            booted_system: read_system_link("/run/booted-system"),
            active_deployment_id,
            path_kind,
        };
        write_frame(&mut send, &hello).await.context("send Hello")?;
        for pending in list_pending_reports(&cfg.state_dir) {
            write_frame(&mut send, &AgentMessage::PendingReport(pending))
                .await
                .context("replay pending report")?;
        }

        *handshake_ok = true;
        state.conn_tx.send_replace(Some(conn.clone()));
        *state.outbox.lock().await = Some(Outbox { control_tx, log_tx });
        writer_task = Some(spawn_session_writer(send, control_rx, log_rx));

        loop {
            tokio::select! {
                () = shutdown.cancelled() => break Ok(()),
                frame = read_frame::<_, ServerMessage>(&mut recv) => match frame {
                    Ok(Some(msg)) => {
                        handle_server_msg(cfg, &conn, state, proxy, launcher, msg).await;
                    }
                    Ok(None) => break Ok(()),
                    Err(err) => break Err(err.into()),
                }
            }
        }
    }
    .await;

    if let Some(task) = writer_task {
        task.abort();
    }
    *state.outbox.lock().await = None;
    state.conn_tx.send_replace(None);
    state.verify_waiters.lock().await.clear();
    res
}

async fn handle_deploy_cmd<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: &Connection,
    state: &SharedState,
    proxy: &CacheProxyHandle,
    launcher: &L,
    deploy: DeployCommand,
) {
    if launcher.is_active().await {
        tracing::info!(
            deployment_id = deploy.deployment_id,
            "ignoring deploy command while deploy-switch is active"
        );
        return;
    }
    let current = read_system_link("/run/current-system");
    if !deploy.force && current.as_deref() == Some(deploy.store_path.as_str()) {
        let now = jiff::Timestamp::now().as_second();
        let report = PhaseReport {
            deployment_id: deploy.deployment_id,
            store_path: deploy.store_path,
            previous_path: current,
            phase: DeployPhase::Succeeded,
            started_at: now,
            finished_at: Some(now),
            diff: None,
        };
        if let Err(err) = write_pending_report(&cfg.state_dir, &report) {
            tracing::error!(
                deployment_id = deploy.deployment_id,
                error = %format!("{err:#}"),
                "failed to persist already-current report"
            );
        }
        let _ = state
            .send_control(AgentMessage::PendingReport(report))
            .await;
        return;
    }
    let prio = if connection_path_kind(conn) == PathKind::Direct {
        PathKind::Direct.cache_priority()
    } else {
        proxy.current_priority()
    };
    state
        .set_active_deployment(&cfg.state_dir, deploy.deployment_id)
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
    }
}

async fn handle_rollback_cmd<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    state: &SharedState,
    launcher: &L,
    deployment_id: u64,
) {
    if launcher.is_active().await {
        tracing::info!(
            deployment_id,
            "ignoring rollback while deploy-switch is active"
        );
        return;
    }
    state
        .set_active_deployment(&cfg.state_dir, deployment_id)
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
        let current = read_system_link("/run/current-system");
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
    }
}

async fn handle_server_msg<L: SwitchLauncher>(
    cfg: &DaemonConfig,
    conn: &Connection,
    state: &SharedState,
    proxy: &CacheProxyHandle,
    launcher: &L,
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
            handle_deploy_cmd(cfg, conn, state, proxy, launcher, deploy).await;
        }
        ServerMessage::Rollback { deployment_id } => {
            handle_rollback_cmd(cfg, state, launcher, deployment_id).await;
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
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_worker_conn(stream, st, dir, expected_uid).await;
                        });
                    }
                    Err(err) => tracing::warn!(error = %err, "worker socket accept failed"),
                }
            }
        }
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
    let initial_active = if launcher.is_active().await {
        read_active_deployment(&cfg.state_dir)
    } else {
        remove_active_deployment(&cfg.state_dir);
        None
    };

    register_mdns(cfg, &endpoint);

    let state = Arc::new(SharedState::new(initial_active));
    let proxy = start_cache_proxy(state.conn_tx.subscribe(), shutdown.clone()).await?;
    let worker_listener = bind_worker_socket(&cfg.worker_socket)?;
    let worker_task = spawn_worker_accept_loop(
        worker_listener,
        Arc::clone(&state),
        cfg.state_dir.clone(),
        expected_uid,
        shutdown.clone(),
    );

    let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]);
    tracing::info!(
        host = %cfg.host,
        endpoint_id = %endpoint.id(),
        server_id = %cfg.server_endpoint_id,
        cache_proxy = %proxy.url(),
        "deploy-agent ready"
    );

    let mut backoff = INITIAL_BACKOFF;
    while !shutdown.is_cancelled() {
        let addr = target_endpoint_addr(cfg);
        let connect_res = tokio::select! {
            () = shutdown.cancelled() => break,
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
                    &state,
                    &proxy,
                    &launcher,
                    &shutdown,
                    &mut handshake_ok,
                )
                .await
                {
                    tracing::warn!(error = %format!("{err:#}"), "session ended with error");
                }
                if handshake_ok {
                    backoff = INITIAL_BACKOFF;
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

    worker_task.abort();
    let _ = std::fs::remove_file(&cfg.worker_socket);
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
        }
    }

    #[tokio::test]
    async fn active_deployment_persists_and_checks_matching_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = SharedState::new(None);
        state.set_active_deployment(tmp.path(), 42).await;
        assert_eq!(read_active_deployment(tmp.path()), Some(42));

        // Mismatched terminal ID must not clear deployment 42.
        state.clear_active_deployment(tmp.path(), Some(41)).await;
        assert_eq!(read_active_deployment(tmp.path()), Some(42));
        assert_eq!(*state.active_deployment.lock().await, Some(42));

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
        let state = Arc::new(SharedState::new(Some(10)));
        let sock = tmp.path().join("sub").join("worker.sock");
        let listener = bind_worker_socket(&sock).expect("bind worker socket");
        let mode = std::fs::metadata(sock.parent().expect("parent"))
            .expect("stat parent")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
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
        assert_eq!(*state.active_deployment.lock().await, Some(10));
    }
}
