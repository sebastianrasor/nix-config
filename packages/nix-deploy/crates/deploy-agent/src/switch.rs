//! Transient-unit switch execution, sleep inhibition, live log streaming, and auto-rollback.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context;
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{
    DeployPhase, LogChunk, PhaseReport, WorkerMessage, WorkerReply, is_safe_store_path,
};
use jiff::Timestamp;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::state::{find_previous_generation, read_system_link, write_pending_report};

const REALISE_RETRIES: usize = 6;
const REALISE_RETRY_DELAY: Duration = Duration::from_secs(5);
const SWITCH_RETRY_DELAY: Duration = Duration::from_secs(15);
const REALISE_TIMEOUT: Duration = Duration::from_mins(30);
const SWITCH_ACTION_TIMEOUT: Duration = Duration::from_mins(10);
const SET_PROFILE_TIMEOUT: Duration = Duration::from_secs(60);
const DIFF_CLOSURES_TIMEOUT: Duration = Duration::from_secs(60);
const UNIT_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_DRAIN_AFTER_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const VERIFY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const REPORT_RETRY_TIMEOUT: Duration = Duration::from_secs(45);
const WORKER_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const PHASE_RETRY_ATTEMPTS: usize = 3;
const PHASE_RETRY_DELAY: Duration = Duration::from_millis(250);
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const LOG_BATCH_BYTES: usize = 4096;
const MAX_LOG_CHUNK_BYTES: usize = 16 * 1024;
const MAX_RETAINED_LOG_BYTES: usize = 64 * 1024;
const LOG_RETAINED_TRUNCATION_MARKER: &str =
    "\n... (log output truncated while daemon unreachable)\n";
const LOG_CHANNEL_CAPACITY: usize = 256;
const SYSTEM_PROFILE: &str = "/nix/var/nix/profiles/system";
const CRITICAL_UNITS_REL_PATH: &str = "etc/deploy-agent/critical-units.json";

/// Read target-generation critical systemd units from `<store_path>/etc/deploy-agent/critical-units.json`.
///
/// Returns `Ok(None)` when the manifest is absent (older generations), `Ok(Some(units))` when
/// present and valid (including `[]`), or an error if reading or parsing fails.
///
/// # Errors
/// Returns an error if the manifest exists but cannot be read or is not a valid JSON array of unit names.
pub fn read_target_critical_units(
    store_path: impl AsRef<Path>,
) -> anyhow::Result<Option<Vec<String>>> {
    let path = store_path.as_ref().join(CRITICAL_UNITS_REL_PATH);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(anyhow::Error::new(err)
                .context(format!("read target critical units {}", path.display())));
        }
    };
    let units = serde_json::from_str::<Vec<String>>(&contents)
        .with_context(|| format!("parse target critical units {}", path.display()))?;
    Ok(Some(units))
}

/// Whether this host also runs `deploy-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRole {
    Agent,
    SelfHost,
}

/// Whether activation uses `test -> verify -> boot` automatic rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackMode {
    Enabled,
    Disabled,
}

/// Whether activation acquires a `systemd-inhibit` sleep/shutdown lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepInhibit {
    Enabled,
    Disabled,
}

/// Whether `deploy-agent switch` applies a new store path or rolls back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchKind {
    Deploy,
    RollbackOnly,
}

/// Shared switch execution policy passed from `daemon` to transient `switch` units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchPolicy {
    pub role: HostRole,
    pub rollback: RollbackMode,
    pub confirm_timeout_secs: u64,
    pub critical_units: Vec<String>,
    pub inhibit_sleep: SleepInhibit,
}

/// Configuration passed to `deploy-agent switch`.
#[derive(Debug, Clone)]
pub struct SwitchConfig {
    pub deployment_id: u64,
    pub store_path: String,
    pub worker_socket: PathBuf,
    pub state_dir: PathBuf,
    pub cache_proxy_url: Option<String>,
    pub cache_priority: u16,
    pub policy: SwitchPolicy,
    pub kind: SwitchKind,
}

/// Abstract side effects for `execute_switch` so rollback paths are testable offline.
pub trait SwitchOps: Send + Sync {
    fn now_secs(&self) -> i64;
    fn current_system(&self) -> Option<String>;
    fn previous_generation(&self, current: &str) -> Option<String>;
    fn realise(&self, cfg: &SwitchConfig) -> impl Future<Output = bool> + Send;
    fn diff_closures(&self, prev: &str, next: &str) -> impl Future<Output = Option<String>> + Send;
    fn switch_action(
        &self,
        store_path: &str,
        action: SwitchAction,
        inhibit_sleep: SleepInhibit,
    ) -> impl Future<Output = bool> + Send;
    fn set_profile(&self, store_path: &str) -> impl Future<Output = bool> + Send;
    fn target_critical_units(&self, store_path: &str) -> Option<Vec<String>>;
    fn units_active(
        &self,
        units: &[String],
        timeout: Duration,
    ) -> impl Future<Output = bool> + Send;
    fn verify_connectivity(&self, timeout: Duration) -> impl Future<Output = bool> + Send;
    fn emit_phase(&self, report: &PhaseReport) -> impl Future<Output = ()> + Send;
    fn submit_final_report(&self, report: &PhaseReport) -> impl Future<Output = ()> + Send;
    fn sleep(&self, dur: Duration) -> impl Future<Output = ()> + Send;
}

/// `switch-to-configuration` subcommand mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchAction {
    Test,
    Boot,
    Switch,
}

impl SwitchAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Boot => "boot",
            Self::Switch => "switch",
        }
    }
}

async fn revert_profile_and_boot<O: SwitchOps>(ops: &O, prev: &str) -> bool {
    ops.set_profile(prev).await
        && ops
            .switch_action(prev, SwitchAction::Boot, SleepInhibit::Disabled)
            .await
}

async fn run_rollback<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    report_store_path: &str,
    started_at: i64,
    diff: Option<&str>,
) -> DeployPhase {
    let Some(prev) = prev_system else {
        return DeployPhase::FailedRollback;
    };
    ops.emit_phase(&PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: report_store_path.to_owned(),
        previous_path: Some(prev.to_owned()),
        phase: DeployPhase::RollingBack,
        started_at,
        finished_at: None,
        diff: diff.map(str::to_owned),
        recovery: None,
        quarantined: false,
    })
    .await;
    if ops
        .switch_action(prev, SwitchAction::Test, SleepInhibit::Disabled)
        .await
    {
        DeployPhase::RolledBack
    } else {
        DeployPhase::FailedRollback
    }
}

async fn verify_generation<O: SwitchOps>(cfg: &SwitchConfig, ops: &O) -> bool {
    let target_units = ops.target_critical_units(&cfg.store_path);
    let critical_units = target_units
        .as_deref()
        .unwrap_or(&cfg.policy.critical_units);
    let deadline = Instant::now() + Duration::from_secs(cfg.policy.confirm_timeout_secs.max(5));
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let remaining = deadline.saturating_duration_since(now);
        let units_ok = ops
            .units_active(critical_units, remaining.min(UNIT_CHECK_TIMEOUT))
            .await;
        let conn_remaining = deadline.saturating_duration_since(Instant::now());
        if units_ok
            && !conn_remaining.is_zero()
            && ops
                .verify_connectivity(conn_remaining.min(Duration::from_secs(10)))
                .await
        {
            return true;
        }
        let sleep_for =
            VERIFY_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
        if sleep_for.is_zero() {
            return false;
        }
        ops.sleep(sleep_for).await;
    }
}

async fn realise_with_retries<O: SwitchOps>(cfg: &SwitchConfig, ops: &O) -> bool {
    for attempt in 0..REALISE_RETRIES {
        if ops.realise(cfg).await {
            return true;
        }
        if attempt + 1 < REALISE_RETRIES {
            ops.sleep(REALISE_RETRY_DELAY).await;
        }
    }
    false
}

async fn execute_rollback_only<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    started_at: i64,
) -> (String, DeployPhase) {
    let target_prev = prev_system.and_then(|cur| ops.previous_generation(cur));
    let report_store_path = target_prev
        .clone()
        .or_else(|| prev_system.map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    let phase = run_rollback(
        cfg,
        ops,
        target_prev.as_deref(),
        &report_store_path,
        started_at,
        None,
    )
    .await;
    let final_phase = if phase == DeployPhase::RolledBack
        && let Some(prev) = target_prev.as_deref()
    {
        if revert_profile_and_boot(ops, prev).await {
            DeployPhase::RolledBack
        } else {
            DeployPhase::FailedRollback
        }
    } else {
        phase
    };
    (report_store_path, final_phase)
}

async fn execute_deploy<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    started_at: i64,
) -> (Option<String>, DeployPhase) {
    if !is_safe_store_path(&cfg.store_path) {
        tracing::error!(store_path = %cfg.store_path, "refusing unsafe store path");
        return (None, DeployPhase::FailedSwitch);
    }
    ops.emit_phase(&PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: cfg.store_path.clone(),
        previous_path: prev_system.map(str::to_owned),
        phase: DeployPhase::Realising,
        started_at,
        finished_at: None,
        diff: None,
        recovery: None,
        quarantined: false,
    })
    .await;
    if !realise_with_retries(cfg, ops).await {
        return (None, DeployPhase::FailedRealise);
    }
    let diff = match prev_system {
        Some(prev) => ops.diff_closures(prev, &cfg.store_path).await,
        None => None,
    };
    ops.emit_phase(&PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: cfg.store_path.clone(),
        previous_path: prev_system.map(str::to_owned),
        phase: DeployPhase::Switching,
        started_at,
        finished_at: None,
        diff: diff.clone(),
        recovery: None,
        quarantined: false,
    })
    .await;

    let phase = if cfg.policy.rollback == RollbackMode::Enabled {
        run_rollback_capable_switch(cfg, ops, prev_system, started_at, diff.as_deref()).await
    } else if ops.set_profile(&cfg.store_path).await
        && (ops
            .switch_action(
                &cfg.store_path,
                SwitchAction::Switch,
                cfg.policy.inhibit_sleep,
            )
            .await
            || {
                ops.sleep(SWITCH_RETRY_DELAY).await;
                ops.switch_action(
                    &cfg.store_path,
                    SwitchAction::Switch,
                    cfg.policy.inhibit_sleep,
                )
                .await
            })
    {
        DeployPhase::Succeeded
    } else {
        DeployPhase::FailedSwitch
    };
    (diff, phase)
}

/// Execute a deployment (or rollback-only operation) and durably report the outcome.
pub async fn execute_switch<O: SwitchOps>(cfg: &SwitchConfig, ops: &O) -> DeployPhase {
    let started_at = ops.now_secs();
    let prev_system = ops.current_system();

    let (report_store_path, diff, final_phase) = if cfg.kind == SwitchKind::RollbackOnly {
        let (path, phase) =
            execute_rollback_only(cfg, ops, prev_system.as_deref(), started_at).await;
        (path, None, phase)
    } else {
        let (diff, phase) = execute_deploy(cfg, ops, prev_system.as_deref(), started_at).await;
        (cfg.store_path.clone(), diff, phase)
    };

    let report = PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: report_store_path,
        previous_path: prev_system,
        phase: final_phase,
        started_at,
        finished_at: Some(ops.now_secs()),
        diff,
        recovery: None,
        quarantined: false,
    };
    ops.submit_final_report(&report).await;
    final_phase
}

async fn run_rollback_capable_switch<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    started_at: i64,
    diff: Option<&str>,
) -> DeployPhase {
    if !ops
        .switch_action(
            &cfg.store_path,
            SwitchAction::Test,
            cfg.policy.inhibit_sleep,
        )
        .await
    {
        return run_rollback(cfg, ops, prev_system, &cfg.store_path, started_at, diff).await;
    }

    ops.emit_phase(&PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: cfg.store_path.clone(),
        previous_path: prev_system.map(str::to_owned),
        phase: DeployPhase::Verifying,
        started_at,
        finished_at: None,
        diff: diff.map(str::to_owned),
        recovery: None,
        quarantined: false,
    })
    .await;
    if !verify_generation(cfg, ops).await {
        return run_rollback(cfg, ops, prev_system, &cfg.store_path, started_at, diff).await;
    }

    ops.emit_phase(&PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: cfg.store_path.clone(),
        previous_path: prev_system.map(str::to_owned),
        phase: DeployPhase::Committing,
        started_at,
        finished_at: None,
        diff: diff.map(str::to_owned),
        recovery: None,
        quarantined: false,
    })
    .await;
    let profile_updated = ops.set_profile(&cfg.store_path).await;
    let committed = profile_updated
        && ops
            .switch_action(
                &cfg.store_path,
                SwitchAction::Boot,
                cfg.policy.inhibit_sleep,
            )
            .await;
    if committed {
        DeployPhase::Succeeded
    } else {
        let phase = run_rollback(cfg, ops, prev_system, &cfg.store_path, started_at, diff).await;
        if profile_updated {
            // Always restore the system profile link if we mutated it, even when rollback `test` failed.
            let reverted = match prev_system {
                Some(prev) => revert_profile_and_boot(ops, prev).await,
                None => false,
            };
            if phase == DeployPhase::RolledBack && reverted {
                DeployPhase::RolledBack
            } else {
                DeployPhase::FailedRollback
            }
        } else {
            phase
        }
    }
}

/// Real OS/systemd/Unix-socket implementation of [`SwitchOps`].
#[derive(Debug)]
pub struct SystemSwitchOps {
    worker_socket: PathBuf,
    state_dir: PathBuf,
    deployment_id: u64,
    log_tx: mpsc::Sender<String>,
}

impl SystemSwitchOps {
    /// Spawn a background log-batching task connected to `worker_socket` and return ops handle.
    #[must_use]
    pub fn start(
        worker_socket: PathBuf,
        state_dir: PathBuf,
        deployment_id: u64,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (log_tx, log_rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
        let sock = worker_socket.clone();
        let task = tokio::spawn(run_log_sender(sock, deployment_id, log_rx));
        (
            Self {
                worker_socket,
                state_dir,
                deployment_id,
                log_tx,
            },
            task,
        )
    }

    fn emit_line(&self, line: &str) {
        if self.log_tx.try_send(format!("{line}\n")).is_err() {
            tracing::debug!("dropping log line (channel full or closed)");
        }
    }

    async fn run_streamed(&self, mut cmd: Command, label: &str, timeout: Duration) -> bool {
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.emit_line(&format!("failed to spawn {label}: {err}"));
                return false;
            }
        };
        let out_task = child
            .stdout
            .take()
            .map(|out| tokio::spawn(drain_stream(out, self.log_tx.clone())));
        let err_task = child
            .stderr
            .take()
            .map(|err| tokio::spawn(drain_stream(err, self.log_tx.clone())));
        let Ok(status) = tokio::time::timeout(timeout, child.wait()).await else {
            self.emit_line(&format!("{label} timed out after {timeout:?}; killing"));
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            if let Some(t) = out_task {
                t.abort();
            }
            if let Some(t) = err_task {
                t.abort();
            }
            return false;
        };
        for task in [out_task, err_task].into_iter().flatten() {
            let abort_handle = task.abort_handle();
            if tokio::time::timeout(STREAM_DRAIN_AFTER_EXIT_TIMEOUT, task)
                .await
                .is_err()
            {
                abort_handle.abort();
            }
        }
        match status {
            Ok(s) => s.success(),
            Err(err) => {
                self.emit_line(&format!("wait failed for {label}: {err}"));
                false
            }
        }
    }
}

fn split_utf8_at(text: &str, max_bytes: usize) -> (&str, &str) {
    if text.len() <= max_bytes {
        return (text, "");
    }
    let mut end = text.floor_char_boundary(max_bytes);
    if end == 0 {
        end = text.chars().next().map_or(0, char::len_utf8);
    }
    text.split_at(end)
}

async fn drain_stream<R: tokio::io::AsyncRead + Unpin>(reader: R, tx: mpsc::Sender<String>) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut pending = Vec::new();
    loop {
        buf.clear();
        match (&mut reader)
            .take(MAX_LOG_CHUNK_BYTES as u64)
            .read_until(b'\n', &mut buf)
            .await
        {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                pending.extend_from_slice(&buf);
                let ends_newline = buf.last() == Some(&b'\n');
                let emit_len = if ends_newline {
                    pending.len()
                } else {
                    match std::str::from_utf8(&pending) {
                        Err(err) if err.error_len().is_none() => err.valid_up_to(),
                        Ok(_) | Err(_) => pending.len(),
                    }
                };
                if emit_len > 0 {
                    let text = String::from_utf8_lossy(&pending[..emit_len]);
                    let mut rest = text.as_ref();
                    while !rest.is_empty() {
                        let (chunk, tail) = split_utf8_at(rest, MAX_LOG_CHUNK_BYTES);
                        if tx.try_send(chunk.to_owned()).is_err() {
                            tracing::debug!("dropping log chunk (channel full or closed)");
                        }
                        rest = tail;
                    }
                    pending.drain(..emit_len);
                }
            }
        }
    }
    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending);
        let mut rest = text.as_ref();
        while !rest.is_empty() {
            let (chunk, tail) = split_utf8_at(rest, MAX_LOG_CHUNK_BYTES);
            let _ = tx.try_send(chunk.to_owned());
            rest = tail;
        }
    }
}

async fn send_worker_msg(
    socket: &Path,
    msg: &WorkerMessage,
    timeout: Duration,
) -> Option<WorkerReply> {
    if timeout.is_zero() {
        return None;
    }
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(socket).await.ok()?;
        write_frame(&mut stream, msg).await.ok()?;
        read_frame(&mut stream).await.ok().flatten()
    })
    .await
    .ok()
    .flatten()
}

async fn run_log_sender(socket: PathBuf, deployment_id: u64, mut rx: mpsc::Receiver<String>) {
    let mut seq = 0u64;
    let mut buf = String::new();
    let mut truncated = false;
    let mut tick = tokio::time::interval(LOG_FLUSH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_line = rx.recv() => {
                if let Some(line) = maybe_line {
                    if !buf.is_empty() && buf.len() + line.len() > MAX_LOG_CHUNK_BYTES
                        && flush_log_buf(&socket, deployment_id, &mut seq, &mut buf).await
                    {
                        truncated = false;
                    }
                    if buf.len() + line.len() <= MAX_RETAINED_LOG_BYTES {
                        buf.push_str(&line);
                    } else if !truncated {
                        truncated = true;
                        buf.push_str(LOG_RETAINED_TRUNCATION_MARKER);
                    }
                    if buf.len() >= LOG_BATCH_BYTES
                        && flush_log_buf(&socket, deployment_id, &mut seq, &mut buf).await
                    {
                        truncated = false;
                    }
                } else {
                    for attempt in 0..PHASE_RETRY_ATTEMPTS {
                        if flush_log_buf(&socket, deployment_id, &mut seq, &mut buf).await {
                            break;
                        }
                        if attempt + 1 < PHASE_RETRY_ATTEMPTS {
                            tokio::time::sleep(PHASE_RETRY_DELAY).await;
                        }
                    }
                    break;
                }
            }
            _ = tick.tick() => {
                if !buf.is_empty()
                    && flush_log_buf(&socket, deployment_id, &mut seq, &mut buf).await
                {
                    truncated = false;
                }
            }
        }
    }
}

async fn flush_log_buf(socket: &Path, deployment_id: u64, seq: &mut u64, buf: &mut String) -> bool {
    while !buf.is_empty() {
        let (head, tail) = split_utf8_at(buf, MAX_LOG_CHUNK_BYTES);
        let msg = WorkerMessage::LogChunk(LogChunk {
            deployment_id,
            seq: *seq,
            text: head.to_owned(),
        });
        let rest = tail.to_owned();
        if matches!(
            send_worker_msg(socket, &msg, WORKER_RPC_TIMEOUT).await,
            Some(WorkerReply::Ok | WorkerReply::Acked)
        ) {
            *seq += 1;
            *buf = rest;
        } else {
            return false;
        }
    }
    true
}

fn maybe_inhibit(program: &str, args: &[&str], inhibit_sleep: SleepInhibit) -> Command {
    if inhibit_sleep == SleepInhibit::Enabled {
        let mut cmd = Command::new("systemd-inhibit");
        cmd.args([
            "--what=sleep:shutdown",
            "--who=deploy-switch",
            "--why=NixOS system activation",
            "--mode=block",
            "--",
            program,
        ])
        .args(args);
        cmd
    } else {
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    }
}

impl SwitchOps for SystemSwitchOps {
    fn now_secs(&self) -> i64 {
        Timestamp::now().as_second()
    }

    fn current_system(&self) -> Option<String> {
        read_system_link("/run/current-system")
    }

    fn previous_generation(&self, current: &str) -> Option<String> {
        find_previous_generation(Path::new("/nix/var/nix/profiles"), current)
    }

    async fn realise(&self, cfg: &SwitchConfig) -> bool {
        if !is_safe_store_path(&cfg.store_path) {
            self.emit_line(&format!("refusing unsafe store path {:?}", cfg.store_path));
            return false;
        }
        let mut args = vec!["--realise"];
        let substituters;
        if cfg.policy.role == HostRole::Agent
            && let Some(proxy_url) = cfg.cache_proxy_url.as_deref()
        {
            substituters = format!(
                "https://cache.nixos.org {proxy_url}?priority={}",
                cfg.cache_priority
            );
            args.extend(["--option", "substituters", substituters.as_str()]);
        }
        args.extend(["--", cfg.store_path.as_str()]);
        let cmd = maybe_inhibit("nix-store", &args, cfg.policy.inhibit_sleep);
        let ok = self
            .run_streamed(cmd, "nix-store --realise", REALISE_TIMEOUT)
            .await;
        if !ok {
            self.emit_line("nix-store --realise failed; retrying if attempts remain...");
        }
        ok
    }

    async fn diff_closures(&self, prev: &str, next: &str) -> Option<String> {
        if !is_safe_store_path(prev) || !is_safe_store_path(next) {
            return None;
        }
        let mut cmd = Command::new("nix");
        cmd.args([
            "--extra-experimental-features",
            "nix-command",
            "store",
            "diff-closures",
            "--",
            prev,
            next,
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
        let out = tokio::time::timeout(DIFF_CLOSURES_TIMEOUT, cmd.output())
            .await
            .ok()?
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn switch_action(
        &self,
        store_path: &str,
        action: SwitchAction,
        inhibit_sleep: SleepInhibit,
    ) -> bool {
        if !is_safe_store_path(store_path) {
            self.emit_line(&format!("refusing unsafe store path {store_path:?}"));
            return false;
        }
        let bin = format!("{store_path}/bin/switch-to-configuration");
        let cmd = maybe_inhibit(&bin, &[action.as_str()], inhibit_sleep);
        self.run_streamed(
            cmd,
            &format!("switch-to-configuration {}", action.as_str()),
            SWITCH_ACTION_TIMEOUT,
        )
        .await
    }

    async fn set_profile(&self, store_path: &str) -> bool {
        if !is_safe_store_path(store_path) {
            self.emit_line(&format!("refusing unsafe store path {store_path:?}"));
            return false;
        }
        let mut cmd = Command::new("nix-env");
        cmd.args(["-p", SYSTEM_PROFILE, "--set", "--", store_path]);
        self.run_streamed(cmd, "nix-env --set", SET_PROFILE_TIMEOUT)
            .await
    }

    fn target_critical_units(&self, store_path: &str) -> Option<Vec<String>> {
        if !is_safe_store_path(store_path) {
            self.emit_line(&format!("refusing unsafe store path {store_path:?}"));
            return None;
        }
        match read_target_critical_units(store_path) {
            Ok(units) => units,
            Err(err) => {
                tracing::warn!(
                    store_path,
                    error = %format!("{err:#}"),
                    "failed to load target critical units; falling back to daemon policy"
                );
                self.emit_line(&format!(
                    "failed to load target critical units ({err:#}); falling back to daemon policy"
                ));
                None
            }
        }
    }

    async fn units_active(&self, units: &[String], timeout: Duration) -> bool {
        if timeout.is_zero() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        for unit in units {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let mut cmd = Command::new("systemctl");
            cmd.args(["is-active", "--", unit])
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            let Ok(Ok(out)) = tokio::time::timeout(remaining, cmd.output()).await else {
                self.emit_line(&format!("timed out or failed checking unit {unit}"));
                return false;
            };
            if String::from_utf8_lossy(&out.stdout).trim() != "active" {
                self.emit_line(&format!("waiting for critical unit {unit} to be active"));
                return false;
            }
        }
        true
    }

    async fn verify_connectivity(&self, timeout: Duration) -> bool {
        let msg = WorkerMessage::VerifyConnectivity {
            timeout_secs: timeout.as_secs().max(1),
        };
        matches!(
            send_worker_msg(&self.worker_socket, &msg, timeout).await,
            Some(WorkerReply::Verified { reachable: true })
        )
    }

    async fn emit_phase(&self, report: &PhaseReport) {
        let msg = WorkerMessage::PhaseUpdate(report.clone());
        for attempt in 0..PHASE_RETRY_ATTEMPTS {
            if send_worker_msg(&self.worker_socket, &msg, WORKER_RPC_TIMEOUT)
                .await
                .is_some()
            {
                return;
            }
            if attempt + 1 < PHASE_RETRY_ATTEMPTS {
                tokio::time::sleep(PHASE_RETRY_DELAY).await;
            }
        }
    }

    async fn submit_final_report(&self, report: &PhaseReport) {
        if let Err(err) = write_pending_report(&self.state_dir, report) {
            tracing::warn!(error = %format!("{err:#}"), "failed to persist pending report");
        }
        let deadline = Instant::now() + REPORT_RETRY_TIMEOUT;
        let msg = WorkerMessage::FinalReport(report.clone());
        while let Some(remaining) = deadline.checked_duration_since(Instant::now())
            && !remaining.is_zero()
        {
            let rpc_timeout = remaining.min(WORKER_RPC_TIMEOUT);
            if matches!(
                send_worker_msg(&self.worker_socket, &msg, rpc_timeout).await,
                Some(WorkerReply::Ok | WorkerReply::Acked)
            ) {
                return;
            }
            let sleep_for =
                Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now()));
            if sleep_for.is_zero() {
                break;
            }
            tokio::time::sleep(sleep_for).await;
        }
        tracing::warn!(
            deployment_id = self.deployment_id,
            "timed out delivering final report to daemon; left pending report for replay"
        );
    }

    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::UnixListener;

    use super::*;

    #[test]
    fn split_utf8_at_handles_multibyte_boundaries() {
        let (head, tail) = split_utf8_at("éé", 3);
        assert_eq!(head, "é");
        assert_eq!(tail, "é");

        let (head, tail) = split_utf8_at("é", 1);
        assert_eq!(head, "é");
        assert_eq!(tail, "");
    }

    #[tokio::test]
    async fn drain_stream_caps_long_lines_and_preserves_utf8() {
        let long = format!("{}{}\n", "a".repeat(MAX_LOG_CHUNK_BYTES - 1), "éé");
        let (tx, mut rx) = mpsc::channel(16);
        drain_stream(std::io::Cursor::new(long.into_bytes()), tx).await;

        let mut combined = String::new();
        let mut count = 0usize;
        while let Ok(chunk) = rx.try_recv() {
            assert!(chunk.len() <= MAX_LOG_CHUNK_BYTES);
            combined.push_str(&chunk);
            count += 1;
        }
        assert!(count >= 2);
        assert!(combined.ends_with("éé\n"));
        assert_eq!(combined.len(), MAX_LOG_CHUNK_BYTES - 1 + "éé\n".len());
    }

    #[tokio::test]
    async fn run_log_sender_retains_on_dropped_and_marks_truncation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("worker.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_c = std::sync::Arc::clone(&received);
        let server = tokio::spawn(async move {
            let mut dropped_once = false;
            while let Ok((mut stream, _)) = listener.accept().await {
                let Ok(Some(msg)) = read_frame::<_, WorkerMessage>(&mut stream).await else {
                    continue;
                };
                if let WorkerMessage::LogChunk(chunk) = msg {
                    if dropped_once {
                        rec_c.lock().expect("lock").push(chunk.text);
                        let _ = write_frame(&mut stream, &WorkerReply::Ok).await;
                    } else {
                        dropped_once = true;
                        let _ = write_frame(&mut stream, &WorkerReply::Dropped).await;
                    }
                }
            }
        });

        let (tx, rx) = mpsc::channel(16);
        let sender = tokio::spawn(run_log_sender(sock, 1, rx));
        tx.send("hello ".to_owned()).await.expect("send1");
        tx.send("world\n".to_owned()).await.expect("send2");
        // Overflow retained buffer while daemon is rejecting/dropping chunks.
        tx.send("x".repeat(MAX_RETAINED_LOG_BYTES + 10))
            .await
            .expect("send overflow");
        drop(tx);
        sender.await.expect("sender finished");
        server.abort();

        let joined = received.lock().expect("lock").join("");
        assert!(joined.contains("hello world\n"), "got {joined:?}");
        assert!(
            joined.contains("truncated while daemon unreachable"),
            "got {joined:?}"
        );
    }
}
