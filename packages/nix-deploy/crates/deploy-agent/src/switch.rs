//! Transient-unit switch execution, sleep inhibition, live log streaming, and auto-rollback.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context;
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{
    DeployPhase, FailedRollbackStage, LogChunk, PhaseReport, RecoverySummary, TriggerUnit,
    WorkerMessage, WorkerReply, is_safe_store_path,
};
use jiff::Timestamp;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::recovery::{
    DEFAULT_SOAK_SECS, ExternalMountProbe, HealthManifest, MountUnitSnapshot,
    RejectedClosureRecord, SYSTEMCTL_SHOW_PROPERTIES, UnitHealthRecord, WatchedUnit,
    classify_external_mount_outage, clear_rejected_closure, parse_systemctl_show,
    read_target_health_manifest, record_rejected_closure, scan_forensic_snapshots,
};
use crate::state::{find_previous_generation, read_system_link, write_pending_report};

const REALISE_RETRIES: usize = 6;
const REALISE_RETRY_DELAY: Duration = Duration::from_secs(5);
const SWITCH_RETRY_DELAY: Duration = Duration::from_secs(15);
const REALISE_TIMEOUT: Duration = Duration::from_mins(30);
const SWITCH_ACTION_TIMEOUT: Duration = Duration::from_mins(10);
const SET_PROFILE_TIMEOUT: Duration = Duration::from_secs(60);
const DIFF_CLOSURES_TIMEOUT: Duration = Duration::from_secs(60);
const UNIT_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const RESTART_RESET_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_UNITS_TIMEOUT: Duration = Duration::from_secs(60);
const MOUNT_ESCAPE_TIMEOUT: Duration = Duration::from_secs(3);
const MOUNT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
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
const PROFILES_DIR: &str = "/nix/var/nix/profiles";
const DEFAULT_GCROOTS_DIR: &str = "/run/deploy-agent/gcroots";
const DEFAULT_STATE_DIR: &str = "/var/lib/deploy-agent";
const SNAPSHOTS_DIR: &str = "/persist/snapshots";
const CRITICAL_UNITS_REL_PATH: &str = "etc/deploy-agent/critical-units.json";
const NFS_PORT: u16 = 2049;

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
    pub force: bool,
}

/// Handle holding a `systemd-inhibit` sleep/shutdown lock until explicitly released or dropped.
#[derive(Debug)]
pub struct InhibitGuard {
    child: Option<tokio::process::Child>,
}

impl InhibitGuard {
    /// Return a no-op guard when sleep inhibition is disabled or unavailable.
    #[must_use]
    pub const fn noop() -> Self {
        Self { child: None }
    }

    /// Terminate and wait for the underlying `systemd-inhibit` child process.
    pub async fn release(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

/// Abstract side effects for `execute_switch` so rollback paths are testable offline.
pub trait SwitchOps: Send + Sync {
    fn now_secs(&self) -> i64;
    fn monotonic_now(&self) -> Instant {
        Instant::now()
    }
    fn current_system(&self) -> Option<String>;
    fn system_profile_target(&self) -> Option<String> {
        None
    }
    fn previous_generation(&self, current: &str) -> Option<String>;
    fn realise(&self, cfg: &SwitchConfig) -> impl Future<Output = bool> + Send;
    fn pin_gc_root(&self, _name: &str, _store_path: &str) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
    fn cleanup_gc_roots(&self) {}
    fn acquire_inhibit_guard(
        &self,
        _mode: SleepInhibit,
    ) -> impl Future<Output = InhibitGuard> + Send {
        std::future::ready(InhibitGuard::noop())
    }
    fn diff_closures(&self, prev: &str, next: &str) -> impl Future<Output = Option<String>> + Send;
    fn switch_action(
        &self,
        store_path: &str,
        action: SwitchAction,
    ) -> impl Future<Output = bool> + Send;
    fn set_profile(&self, store_path: &str) -> impl Future<Output = bool> + Send;
    fn delete_generations_for_path(&self, _store_path: &str) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
    fn target_critical_units(&self, store_path: &str) -> Option<Vec<String>>;
    fn target_health_manifest(&self, _store_path: &str) -> Option<HealthManifest> {
        None
    }
    fn query_unit_health(
        &self,
        _units: &[String],
        _timeout: Duration,
    ) -> impl Future<Output = Option<Vec<UnitHealthRecord>>> + Send {
        std::future::ready(Some(Vec::new()))
    }
    fn restart_units(
        &self,
        _units: &[String],
        _timeout: Duration,
    ) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
    fn probe_external_mounts(
        &self,
        _mount_paths: &[String],
        _unas_host: Option<&str>,
    ) -> impl Future<Output = ExternalMountProbe> + Send {
        std::future::ready(ExternalMountProbe::default())
    }
    fn verify_connectivity(&self, timeout: Duration) -> impl Future<Output = bool> + Send;
    fn emit_phase(&self, report: &PhaseReport) -> impl Future<Output = ()> + Send;
    fn submit_final_report(&self, report: &PhaseReport) -> impl Future<Output = ()> + Send;
    fn sleep(&self, dur: Duration) -> impl Future<Output = ()> + Send;
    fn log_line(&self, _line: &str) {}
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

struct RollbackOutcome {
    phase: DeployPhase,
    recovery: Option<RecoverySummary>,
    quarantined: bool,
}

struct SwitchOutcome {
    report_store_path: String,
    phase: DeployPhase,
    diff: Option<String>,
    recovery: Option<RecoverySummary>,
    quarantined: bool,
}

async fn revert_profile_and_boot<O: SwitchOps>(
    ops: &O,
    prev: &str,
    delete_next: Option<&str>,
) -> bool {
    if !ops.set_profile(prev).await {
        return false;
    }
    if let Some(next) = delete_next.filter(|n| *n != prev)
        && !ops.delete_generations_for_path(next).await
    {
        return false;
    }
    ops.switch_action(prev, SwitchAction::Boot).await
}

fn resolve_manifest<O: SwitchOps>(cfg: &SwitchConfig, ops: &O, store_path: &str) -> HealthManifest {
    if let Some(manifest) = ops.target_health_manifest(store_path) {
        return manifest;
    }
    let critical_units = ops
        .target_critical_units(store_path)
        .unwrap_or_else(|| cfg.policy.critical_units.clone());
    HealthManifest {
        soak_secs: DEFAULT_SOAK_SECS,
        unas_host: None,
        critical_units,
        stateful_units: Vec::new(),
    }
}

async fn capture_baseline<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev: &str,
) -> HashSet<String> {
    let manifest = resolve_manifest(cfg, ops, prev);
    let unit_names: Vec<String> = manifest
        .watched_units()
        .into_iter()
        .map(|u| u.unit)
        .collect();
    if unit_names.is_empty() {
        return HashSet::new();
    }
    let Some(records) = ops.query_unit_health(&unit_names, UNIT_CHECK_TIMEOUT).await else {
        ops.log_line("baseline systemctl show failed; assuming no pre-existing unhealthy units");
        return HashSet::new();
    };
    let unhealthy: HashSet<String> = records
        .into_iter()
        .filter(|rec| !rec.is_healthy())
        .map(|rec| rec.unit)
        .collect();
    if !unhealthy.is_empty() {
        let mut names: Vec<&str> = unhealthy.iter().map(String::as_str).collect();
        names.sort_unstable();
        ops.log_line(&format!(
            "baseline excluded pre-existing unhealthy units: {}",
            names.join(", ")
        ));
    }
    unhealthy
}

struct PollEval {
    loaded_watched: Vec<WatchedUnit>,
    healthy_map: HashMap<String, UnitHealthRecord>,
    failures: Vec<TriggerUnit>,
}

fn evaluate_poll(
    watched: &[WatchedUnit],
    records: Vec<UnitHealthRecord>,
    initial_restarts: &mut HashMap<String, u64>,
) -> PollEval {
    let mut by_unit: HashMap<String, UnitHealthRecord> = HashMap::with_capacity(records.len());
    for rec in records {
        initial_restarts
            .entry(rec.unit.clone())
            .or_insert(rec.n_restarts);
        by_unit.insert(rec.unit.clone(), rec);
    }
    let mut loaded_watched = Vec::new();
    let mut healthy_map = HashMap::new();
    let mut failures = Vec::new();
    for entry in watched {
        let Some(rec) = by_unit.get(&entry.unit) else {
            failures.push(TriggerUnit {
                unit: entry.unit.clone(),
                active_state: "unknown".to_owned(),
                sub_state: "missing".to_owned(),
                result: "query_missing".to_owned(),
                restart_delta: 0,
                baseline_unhealthy: false,
            });
            continue;
        };
        if !rec.is_loaded() {
            continue;
        }
        loaded_watched.push(entry.clone());
        if rec.is_healthy() {
            healthy_map.insert(entry.unit.clone(), rec.clone());
        } else {
            let start = initial_restarts.get(&entry.unit).copied();
            failures.push(rec.to_trigger_unit(start, false));
        }
    }
    PollEval {
        loaded_watched,
        healthy_map,
        failures,
    }
}

fn detect_soak_restarts(
    loaded_watched: &[WatchedUnit],
    cur_map: &HashMap<String, UnitHealthRecord>,
    anchor_map: &HashMap<String, UnitHealthRecord>,
    initial_restarts: &HashMap<String, u64>,
) -> Vec<TriggerUnit> {
    loaded_watched
        .iter()
        .filter_map(|entry| {
            let cur = cur_map.get(&entry.unit)?;
            let anchor = anchor_map.get(&entry.unit)?;
            cur.has_restarted_since(anchor)
                .then(|| cur.to_trigger_unit(initial_restarts.get(&entry.unit).copied(), false))
        })
        .collect()
}

async fn verify_connectivity_only<O: SwitchOps>(
    ops: &O,
    deadline: Instant,
) -> Result<(), Vec<TriggerUnit>> {
    loop {
        let now = ops.monotonic_now();
        if now >= deadline {
            return Err(Vec::new());
        }
        let remaining = deadline.saturating_duration_since(now);
        if ops
            .verify_connectivity(remaining.min(Duration::from_secs(10)))
            .await
        {
            return Ok(());
        }
        let sleep_for = VERIFY_POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        if sleep_for.is_zero() {
            return Err(Vec::new());
        }
        ops.sleep(sleep_for).await;
    }
}

async fn verify_soak<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    manifest: &HealthManifest,
    baseline_unhealthy: &HashSet<String>,
    require_connectivity: bool,
) -> Result<(), Vec<TriggerUnit>> {
    let watched: Vec<WatchedUnit> = manifest
        .watched_units()
        .into_iter()
        .filter(|entry| !baseline_unhealthy.contains(&entry.unit))
        .collect();
    let budget = Duration::from_secs(cfg.policy.confirm_timeout_secs.max(5));
    let deadline = ops.monotonic_now() + budget;
    if watched.is_empty() {
        return if require_connectivity {
            verify_connectivity_only(ops, deadline).await
        } else {
            Ok(())
        };
    }

    let unit_names: Vec<String> = watched.iter().map(|entry| entry.unit.clone()).collect();
    let mut initial_restarts: HashMap<String, u64> = HashMap::new();
    let mut soak_anchor: Option<(Instant, HashMap<String, UnitHealthRecord>)> = None;
    let mut last_failures: Vec<TriggerUnit> = Vec::new();
    let max_soak = budget.saturating_sub(VERIFY_POLL_INTERVAL);

    loop {
        let now = ops.monotonic_now();
        if now >= deadline {
            return Err(last_failures);
        }
        let remaining = deadline.saturating_duration_since(now);
        if let Some(records) = ops
            .query_unit_health(&unit_names, remaining.min(UNIT_CHECK_TIMEOUT))
            .await
        {
            let eval = evaluate_poll(&watched, records, &mut initial_restarts);
            if eval.failures.is_empty() {
                let raw_soak = eval
                    .loaded_watched
                    .iter()
                    .map(|w| w.soak_secs.unwrap_or(manifest.soak_secs))
                    .max()
                    .unwrap_or(0);
                let effective_soak = Duration::from_secs(raw_soak).min(max_soak);
                let restarted = soak_anchor.as_ref().map_or_else(Vec::new, |(_, map)| {
                    detect_soak_restarts(
                        &eval.loaded_watched,
                        &eval.healthy_map,
                        map,
                        &initial_restarts,
                    )
                });
                if restarted.is_empty() {
                    let (anchor_time, _) = soak_anchor.get_or_insert((now, eval.healthy_map));
                    if now.saturating_duration_since(*anchor_time) >= effective_soak {
                        let conn_rem = deadline.saturating_duration_since(ops.monotonic_now());
                        if !require_connectivity
                            || (!conn_rem.is_zero()
                                && ops
                                    .verify_connectivity(conn_rem.min(Duration::from_secs(10)))
                                    .await)
                        {
                            return Ok(());
                        }
                    }
                } else {
                    last_failures = restarted;
                    soak_anchor = Some((now, eval.healthy_map));
                }
            } else {
                last_failures = eval.failures;
                soak_anchor = None;
            }
        } else {
            soak_anchor = None;
        }
        let sleep_for =
            VERIFY_POLL_INTERVAL.min(deadline.saturating_duration_since(ops.monotonic_now()));
        if sleep_for.is_zero() {
            return Err(last_failures);
        }
        ops.sleep(sleep_for).await;
    }
}

fn failed_rollback_outcome(
    stage: FailedRollbackStage,
    trigger_units: Vec<TriggerUnit>,
    detail: impl Into<String>,
    quarantined: bool,
) -> RollbackOutcome {
    RollbackOutcome {
        phase: DeployPhase::FailedRollback,
        recovery: Some(RecoverySummary {
            state_restored: false,
            failed_stage: Some(stage),
            trigger_units,
            detail: Some(detail.into()),
            ..RecoverySummary::default()
        }),
        quarantined,
    }
}

async fn classify_rollback_failure<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    manifest: &HealthManifest,
    retry_triggers: Vec<TriggerUnit>,
    boot_reverted: bool,
) -> RollbackOutcome {
    let quarantine = cfg.kind == SwitchKind::Deploy;
    if !boot_reverted {
        return failed_rollback_outcome(
            FailedRollbackStage::BootRevertFailed,
            retry_triggers,
            "failed to revert system profile and bootloader entry",
            quarantine,
        );
    }
    if cfg.kind == SwitchKind::Deploy {
        let watched = manifest.watched_units();
        let mut mount_deps: Vec<String> = Vec::new();
        for failing in &retry_triggers {
            if let Some(entry) = watched.iter().find(|w| w.unit == failing.unit) {
                for dep in &entry.external_mount_deps {
                    if !mount_deps.contains(dep) {
                        mount_deps.push(dep.clone());
                    }
                }
            }
        }
        if !mount_deps.is_empty() {
            let probe = ops
                .probe_external_mounts(&mount_deps, manifest.unas_host.as_deref())
                .await;
            if let Some(reason) = classify_external_mount_outage(&retry_triggers, &watched, &probe)
            {
                return failed_rollback_outcome(
                    FailedRollbackStage::ExternalMountOutage,
                    retry_triggers,
                    reason,
                    false,
                );
            }
        }
    }
    failed_rollback_outcome(
        FailedRollbackStage::StateRecoveryDisabled,
        retry_triggers,
        "previous generation remained unhealthy after rollback retry",
        quarantine,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "rollback escalation threads deployment metadata, baseline, and revert status"
)]
async fn run_rollback<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    report_store_path: &str,
    started_at: i64,
    diff: Option<&str>,
    baseline_unhealthy: &HashSet<String>,
    boot_reverted: bool,
) -> RollbackOutcome {
    let quarantine = cfg.kind == SwitchKind::Deploy;
    let Some(prev) = prev_system else {
        return failed_rollback_outcome(
            FailedRollbackStage::StateRecoveryDisabled,
            Vec::new(),
            "no previous generation available for rollback",
            quarantine,
        );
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
    let test_ok = ops.switch_action(prev, SwitchAction::Test).await;
    if ops.current_system().as_deref() != Some(prev) {
        let stage = if boot_reverted {
            FailedRollbackStage::StateRecoveryDisabled
        } else {
            FailedRollbackStage::BootRevertFailed
        };
        return failed_rollback_outcome(
            stage,
            Vec::new(),
            "rollback switch did not activate previous generation",
            quarantine,
        );
    }

    let manifest = resolve_manifest(cfg, ops, prev);
    let triggers = match verify_soak(cfg, ops, &manifest, baseline_unhealthy, false).await {
        Ok(()) => {
            if !test_ok {
                ops.log_line(
                    "previous generation switch-to-configuration test exited non-zero, \
                     but all watched units passed soak",
                );
            }
            return if boot_reverted {
                RollbackOutcome {
                    phase: DeployPhase::RolledBack,
                    recovery: None,
                    quarantined: false,
                }
            } else {
                failed_rollback_outcome(
                    FailedRollbackStage::BootRevertFailed,
                    Vec::new(),
                    "failed to revert system profile and bootloader entry",
                    quarantine,
                )
            };
        }
        Err(triggers) => triggers,
    };

    let failing_names: Vec<String> = triggers.iter().map(|t| t.unit.clone()).collect();
    if !failing_names.is_empty() {
        let _ = ops
            .restart_units(&failing_names, RESTART_UNITS_TIMEOUT)
            .await;
    }
    match verify_soak(cfg, ops, &manifest, baseline_unhealthy, false).await {
        Ok(()) => {
            if boot_reverted {
                RollbackOutcome {
                    phase: DeployPhase::RolledBack,
                    recovery: None,
                    quarantined: false,
                }
            } else {
                failed_rollback_outcome(
                    FailedRollbackStage::BootRevertFailed,
                    Vec::new(),
                    "failed to revert system profile and bootloader entry",
                    quarantine,
                )
            }
        }
        Err(retry_triggers) => {
            classify_rollback_failure(cfg, ops, &manifest, retry_triggers, boot_reverted).await
        }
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
) -> SwitchOutcome {
    let forensic = scan_forensic_snapshots(Path::new(SNAPSHOTS_DIR));
    if !forensic.is_empty() {
        ops.log_line(&format!(
            "retained forensic snapshots on disk (untouched by rollback-only): {}",
            forensic.join(", ")
        ));
    }
    let target_prev = prev_system.and_then(|cur| ops.previous_generation(cur));
    let report_store_path = target_prev
        .clone()
        .or_else(|| prev_system.map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    let empty_baseline = HashSet::new();
    let rollback = run_rollback(
        cfg,
        ops,
        target_prev.as_deref(),
        &report_store_path,
        started_at,
        None,
        &empty_baseline,
        true,
    )
    .await;
    let (phase, recovery) = if rollback.phase == DeployPhase::RolledBack
        && let Some(prev) = target_prev.as_deref()
    {
        if revert_profile_and_boot(ops, prev, None).await {
            (DeployPhase::RolledBack, None)
        } else {
            (
                DeployPhase::FailedRollback,
                Some(RecoverySummary {
                    failed_stage: Some(FailedRollbackStage::BootRevertFailed),
                    detail: Some("failed to revert system profile and bootloader entry".to_owned()),
                    ..RecoverySummary::default()
                }),
            )
        }
    } else {
        (rollback.phase, rollback.recovery)
    };
    SwitchOutcome {
        report_store_path,
        phase,
        diff: None,
        recovery,
        quarantined: false,
    }
}

async fn execute_deploy<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    started_at: i64,
) -> SwitchOutcome {
    if !is_safe_store_path(&cfg.store_path) {
        tracing::error!(store_path = %cfg.store_path, "refusing unsafe store path");
        return SwitchOutcome {
            report_store_path: cfg.store_path.clone(),
            phase: DeployPhase::FailedSwitch,
            diff: None,
            recovery: None,
            quarantined: false,
        };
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
        return SwitchOutcome {
            report_store_path: cfg.store_path.clone(),
            phase: DeployPhase::FailedRealise,
            diff: None,
            recovery: None,
            quarantined: false,
        };
    }
    if let Some(prev) = prev_system {
        let _ = ops.pin_gc_root("prev", prev).await;
    }
    let inhibit_guard = ops.acquire_inhibit_guard(cfg.policy.inhibit_sleep).await;
    let diff = match prev_system {
        Some(prev) => ops.diff_closures(prev, &cfg.store_path).await,
        None => None,
    };
    let baseline_unhealthy = if cfg.policy.rollback == RollbackMode::Enabled
        && let Some(prev) = prev_system
    {
        capture_baseline(cfg, ops, prev).await
    } else {
        HashSet::new()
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

    let outcome = if cfg.policy.rollback == RollbackMode::Enabled {
        run_rollback_capable_switch(
            cfg,
            ops,
            prev_system,
            started_at,
            diff.as_deref(),
            &baseline_unhealthy,
        )
        .await
    } else if ops.set_profile(&cfg.store_path).await
        && (ops
            .switch_action(&cfg.store_path, SwitchAction::Switch)
            .await
            || {
                ops.sleep(SWITCH_RETRY_DELAY).await;
                ops.switch_action(&cfg.store_path, SwitchAction::Switch)
                    .await
            })
    {
        RollbackOutcome {
            phase: DeployPhase::Succeeded,
            recovery: None,
            quarantined: false,
        }
    } else {
        RollbackOutcome {
            phase: DeployPhase::FailedSwitch,
            recovery: None,
            quarantined: false,
        }
    };
    inhibit_guard.release().await;
    SwitchOutcome {
        report_store_path: cfg.store_path.clone(),
        phase: outcome.phase,
        diff,
        recovery: outcome.recovery,
        quarantined: outcome.quarantined,
    }
}

fn persist_rejection_outcome(cfg: &SwitchConfig, outcome: &SwitchOutcome, now: i64) {
    if cfg.kind != SwitchKind::Deploy {
        return;
    }
    if outcome.phase == DeployPhase::Succeeded {
        if let Err(err) = clear_rejected_closure(&cfg.state_dir, &cfg.store_path, now) {
            tracing::warn!(error = %format!("{err:#}"), "failed to clear rejected closure");
        }
    } else if outcome.quarantined {
        let failed_stage = outcome.recovery.as_ref().and_then(|r| r.failed_stage);
        let reason = outcome
            .recovery
            .as_ref()
            .and_then(|r| r.detail.clone())
            .unwrap_or_else(|| outcome.phase.as_str().to_owned());
        if let Err(err) = record_rejected_closure(
            &cfg.state_dir,
            RejectedClosureRecord {
                store_path: cfg.store_path.clone(),
                deployment_id: cfg.deployment_id,
                rejected_at: now,
                reason,
                failed_stage,
            },
        ) {
            tracing::warn!(error = %format!("{err:#}"), "failed to persist rejected closure");
        }
    }
}

/// Execute a deployment (or rollback-only operation) and durably report the outcome.
pub async fn execute_switch<O: SwitchOps>(cfg: &SwitchConfig, ops: &O) -> DeployPhase {
    let started_at = ops.now_secs();
    let prev_system = ops.current_system();

    let outcome = if cfg.kind == SwitchKind::RollbackOnly {
        execute_rollback_only(cfg, ops, prev_system.as_deref(), started_at).await
    } else {
        execute_deploy(cfg, ops, prev_system.as_deref(), started_at).await
    };
    let finished_at = ops.now_secs();
    persist_rejection_outcome(cfg, &outcome, finished_at);

    let report = PhaseReport {
        deployment_id: cfg.deployment_id,
        store_path: outcome.report_store_path,
        previous_path: prev_system,
        phase: outcome.phase,
        started_at,
        finished_at: Some(finished_at),
        diff: outcome.diff,
        recovery: outcome.recovery,
        quarantined: outcome.quarantined,
    };
    ops.submit_final_report(&report).await;
    ops.cleanup_gc_roots();
    outcome.phase
}

async fn run_rollback_capable_switch<O: SwitchOps>(
    cfg: &SwitchConfig,
    ops: &O,
    prev_system: Option<&str>,
    started_at: i64,
    diff: Option<&str>,
    baseline_unhealthy: &HashSet<String>,
) -> RollbackOutcome {
    if !ops.switch_action(&cfg.store_path, SwitchAction::Test).await {
        return run_rollback(
            cfg,
            ops,
            prev_system,
            &cfg.store_path,
            started_at,
            diff,
            baseline_unhealthy,
            true,
        )
        .await;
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
    let next_manifest = resolve_manifest(cfg, ops, &cfg.store_path);
    if verify_soak(cfg, ops, &next_manifest, baseline_unhealthy, true)
        .await
        .is_err()
    {
        return run_rollback(
            cfg,
            ops,
            prev_system,
            &cfg.store_path,
            started_at,
            diff,
            baseline_unhealthy,
            true,
        )
        .await;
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
    let committed = profile_updated && ops.switch_action(&cfg.store_path, SwitchAction::Boot).await;
    if committed {
        return RollbackOutcome {
            phase: DeployPhase::Succeeded,
            recovery: None,
            quarantined: false,
        };
    }

    let needs_revert = profile_updated
        || prev_system
            .zip(ops.system_profile_target())
            .is_some_and(|(prev, cur_prof)| cur_prof != prev);
    let boot_reverted = if needs_revert {
        match prev_system {
            Some(prev) => revert_profile_and_boot(ops, prev, Some(&cfg.store_path)).await,
            None => false,
        }
    } else {
        true
    };
    run_rollback(
        cfg,
        ops,
        prev_system,
        &cfg.store_path,
        started_at,
        diff,
        baseline_unhealthy,
        boot_reverted,
    )
    .await
}

/// Real OS/systemd/Unix-socket implementation of [`SwitchOps`].
#[derive(Debug)]
pub struct SystemSwitchOps {
    worker_socket: PathBuf,
    state_dir: PathBuf,
    gcroots_dir: PathBuf,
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
        let gcroots_dir = if state_dir == Path::new(DEFAULT_STATE_DIR) {
            PathBuf::from(DEFAULT_GCROOTS_DIR)
        } else {
            state_dir.join("gcroots")
        };
        let task = tokio::spawn(run_log_sender(sock, deployment_id, log_rx));
        (
            Self {
                worker_socket,
                state_dir,
                gcroots_dir,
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

fn find_generations_for_path(profiles_dir: &Path, store_path: &str) -> Vec<u64> {
    let active_num = std::fs::read_link(profiles_dir.join("system"))
        .ok()
        .and_then(|target| {
            target
                .file_name()?
                .to_str()?
                .strip_prefix("system-")?
                .strip_suffix("-link")?
                .parse::<u64>()
                .ok()
        });
    let Ok(entries) = std::fs::read_dir(profiles_dir) else {
        return Vec::new();
    };
    let mut nums: Vec<u64> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let num = name
                .strip_prefix("system-")?
                .strip_suffix("-link")?
                .parse::<u64>()
                .ok()?;
            if active_num == Some(num) {
                return None;
            }
            (read_system_link(entry.path()).as_deref() == Some(store_path)).then_some(num)
        })
        .collect();
    nums.sort_unstable();
    nums
}

async fn probe_single_mount(dep_path: &str) -> (Option<MountUnitSnapshot>, bool) {
    let mut esc_cmd = Command::new("systemd-escape");
    esc_cmd
        .args(["--path", "--", dep_path])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let Ok(Ok(esc_out)) = tokio::time::timeout(MOUNT_ESCAPE_TIMEOUT, esc_cmd.output()).await else {
        return (None, false);
    };
    if !esc_out.status.success() {
        return (None, false);
    }
    let escaped = String::from_utf8_lossy(&esc_out.stdout).trim().to_owned();
    let automount_unit = format!("{escaped}.automount");
    let mount_unit = format!("{escaped}.mount");
    let mut show_cmd = Command::new("systemctl");
    show_cmd
        .args([
            "show",
            "--property=Id,LoadState,ActiveState,SubState,Result",
            "--",
            &automount_unit,
            &mount_unit,
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let Ok(Ok(show_out)) = tokio::time::timeout(UNIT_CHECK_TIMEOUT, show_cmd.output()).await else {
        return (None, false);
    };
    let records = parse_systemctl_show(&String::from_utf8_lossy(&show_out.stdout));
    let automount = records.iter().find(|r| r.unit == automount_unit);
    let mount = records.iter().find(|r| r.unit == mount_unit);
    let mount_loaded = mount.is_some_and(UnitHealthRecord::is_loaded);
    let mount_active = mount.is_some_and(|r| r.active_state == "active");
    let snapshot = MountUnitSnapshot {
        mount_path: dep_path.to_owned(),
        automount_loaded: automount.is_some_and(UnitHealthRecord::is_loaded),
        automount_active: automount.is_some_and(|r| r.active_state == "active"),
        mount_loaded,
        mount_active_state: mount.map_or_else(String::new, |r| r.active_state.clone()),
        mount_result: mount.map_or_else(String::new, |r| r.result.clone()),
    };
    let stat_failed = if mount_loaded && mount_active {
        let mut stat_cmd = Command::new("stat");
        stat_cmd
            .args(["-f", "--", dep_path])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        !matches!(
            tokio::time::timeout(MOUNT_PROBE_TIMEOUT, stat_cmd.status()).await,
            Ok(Ok(status)) if status.success()
        )
    } else {
        false
    };
    (Some(snapshot), stat_failed)
}

impl SwitchOps for SystemSwitchOps {
    fn now_secs(&self) -> i64 {
        Timestamp::now().as_second()
    }

    fn current_system(&self) -> Option<String> {
        read_system_link("/run/current-system")
    }

    fn system_profile_target(&self) -> Option<String> {
        read_system_link(SYSTEM_PROFILE)
    }

    fn previous_generation(&self, current: &str) -> Option<String> {
        find_previous_generation(Path::new(PROFILES_DIR), current)
    }

    async fn realise(&self, cfg: &SwitchConfig) -> bool {
        if !is_safe_store_path(&cfg.store_path) {
            self.emit_line(&format!("refusing unsafe store path {:?}", cfg.store_path));
            return false;
        }
        let _ = std::fs::create_dir_all(&self.gcroots_dir);
        let root_path = self.gcroots_dir.join("next");
        let root_str = root_path.to_string_lossy();
        let mut cmd = Command::new("nix-store");
        cmd.args(["--realise", "--add-root", root_str.as_ref(), "--indirect"]);
        if cfg.policy.role == HostRole::Agent
            && let Some(proxy_url) = cfg.cache_proxy_url.as_deref()
        {
            let substituters = format!(
                "https://cache.nixos.org {proxy_url}?priority={}",
                cfg.cache_priority
            );
            cmd.args(["--option", "substituters", substituters.as_str()]);
        }
        cmd.args(["--", cfg.store_path.as_str()]);
        let ok = self
            .run_streamed(cmd, "nix-store --realise", REALISE_TIMEOUT)
            .await;
        if !ok {
            self.emit_line("nix-store --realise failed; retrying if attempts remain...");
        }
        ok
    }

    async fn pin_gc_root(&self, name: &str, store_path: &str) -> bool {
        if !is_safe_store_path(store_path) {
            return false;
        }
        if let Err(err) = std::fs::create_dir_all(&self.gcroots_dir) {
            self.emit_line(&format!("failed to create gcroots dir: {err}"));
            return false;
        }
        let root_path = self.gcroots_dir.join(name);
        let mut cmd = Command::new("nix-store");
        cmd.args(["--realise", "--add-root"]).arg(&root_path).args([
            "--indirect",
            "--",
            store_path,
        ]);
        self.run_streamed(cmd, &format!("pin GC root {name}"), SET_PROFILE_TIMEOUT)
            .await
    }

    fn cleanup_gc_roots(&self) {
        for name in ["next", "prev"] {
            let _ = std::fs::remove_file(self.gcroots_dir.join(name));
        }
    }

    fn acquire_inhibit_guard(
        &self,
        mode: SleepInhibit,
    ) -> impl Future<Output = InhibitGuard> + Send {
        if mode != SleepInhibit::Enabled {
            return std::future::ready(InhibitGuard::noop());
        }
        let mut cmd = Command::new("systemd-inhibit");
        cmd.args([
            "--what=sleep:shutdown",
            "--who=deploy-switch",
            "--why=NixOS system activation",
            "--mode=block",
            "--",
            "sleep",
            "infinity",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        std::future::ready(match cmd.spawn() {
            Ok(child) => InhibitGuard { child: Some(child) },
            Err(err) => {
                self.emit_line(&format!("failed to acquire systemd-inhibit lock: {err}"));
                InhibitGuard::noop()
            }
        })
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

    async fn switch_action(&self, store_path: &str, action: SwitchAction) -> bool {
        if !is_safe_store_path(store_path) {
            self.emit_line(&format!("refusing unsafe store path {store_path:?}"));
            return false;
        }
        let bin = format!("{store_path}/bin/switch-to-configuration");
        let mut cmd = Command::new(bin);
        cmd.arg(action.as_str());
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

    async fn delete_generations_for_path(&self, store_path: &str) -> bool {
        let gens = find_generations_for_path(Path::new(PROFILES_DIR), store_path);
        if gens.is_empty() {
            return true;
        }
        let mut cmd = Command::new("nix-env");
        cmd.args(["-p", SYSTEM_PROFILE, "--delete-generations"]);
        for gen_num in gens {
            cmd.arg(gen_num.to_string());
        }
        self.run_streamed(cmd, "nix-env --delete-generations", SET_PROFILE_TIMEOUT)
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

    fn target_health_manifest(&self, store_path: &str) -> Option<HealthManifest> {
        if !is_safe_store_path(store_path) {
            self.emit_line(&format!("refusing unsafe store path {store_path:?}"));
            return None;
        }
        match read_target_health_manifest(store_path, DEFAULT_SOAK_SECS) {
            Ok(manifest) => manifest,
            Err(err) => {
                tracing::warn!(
                    store_path,
                    error = %format!("{err:#}"),
                    "failed to load health-units.json; falling back to critical-units.json"
                );
                self.emit_line(&format!(
                    "failed to load health-units.json ({err:#}); falling back to critical-units.json"
                ));
                None
            }
        }
    }

    async fn query_unit_health(
        &self,
        units: &[String],
        timeout: Duration,
    ) -> Option<Vec<UnitHealthRecord>> {
        if units.is_empty() {
            return Some(Vec::new());
        }
        if timeout.is_zero() {
            return None;
        }
        let prop_arg = format!("--property={SYSTEMCTL_SHOW_PROPERTIES}");
        let mut cmd = Command::new("systemctl");
        cmd.arg("show")
            .arg(prop_arg)
            .arg("--")
            .args(units)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let Ok(Ok(out)) = tokio::time::timeout(timeout, cmd.output()).await else {
            self.emit_line("timed out or failed querying unit health via systemctl show");
            return None;
        };
        Some(parse_systemctl_show(&String::from_utf8_lossy(&out.stdout)))
    }

    async fn restart_units(&self, units: &[String], timeout: Duration) -> bool {
        if units.is_empty() {
            return true;
        }
        let mut reset_cmd = Command::new("systemctl");
        reset_cmd.arg("reset-failed").arg("--").args(units);
        let _ = self
            .run_streamed(reset_cmd, "systemctl reset-failed", RESTART_RESET_TIMEOUT)
            .await;

        let mut restart_cmd = Command::new("systemctl");
        restart_cmd.arg("restart").arg("--").args(units);
        self.run_streamed(restart_cmd, "systemctl restart", timeout)
            .await
    }

    async fn probe_external_mounts(
        &self,
        mount_paths: &[String],
        unas_host: Option<&str>,
    ) -> ExternalMountProbe {
        let tcp_reachable = if let Some(host) = unas_host.filter(|h| !h.is_empty()) {
            Some(matches!(
                tokio::time::timeout(
                    MOUNT_PROBE_TIMEOUT,
                    tokio::net::TcpStream::connect((host, NFS_PORT)),
                )
                .await,
                Ok(Ok(_))
            ))
        } else {
            None
        };
        let mut mounts = Vec::new();
        let mut failed_stat_paths = Vec::new();
        for dep_path in mount_paths {
            let (snapshot, stat_failed) = probe_single_mount(dep_path).await;
            if let Some(snap) = snapshot {
                mounts.push(snap);
            }
            if stat_failed {
                failed_stat_paths.push(dep_path.clone());
            }
        }
        ExternalMountProbe {
            tcp_reachable,
            failed_stat_paths,
            mounts,
        }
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

    fn log_line(&self, line: &str) {
        self.emit_line(line);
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
