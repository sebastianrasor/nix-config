//! Health manifests, systemd telemetry parsing, UNAS outage classification, and closure rejection.

use std::path::{Path, PathBuf};

use anyhow::Context;
use deploy_recovery::{FORENSIC_SNAPSHOT_PREFIX, FailedRollbackStage, TriggerUnit};
use serde::{Deserialize, Serialize};

/// Default continuous stability soak window in seconds when a unit omits `soak_secs`.
pub const DEFAULT_SOAK_SECS: u64 = 15;

/// Maximum number of rejected closure entries retained in `rejected-closures.json`.
pub const MAX_REJECTED_CLOSURES: usize = 64;

/// Retention duration for rejected closures in seconds (90 days).
pub const REJECTED_CLOSURE_TTL_SECS: i64 = 90 * 86_400;

/// Maximum byte size accepted when reading `rejected-closures.json`.
const MAX_REJECTED_CLOSURES_BYTES: u64 = 256 * 1024;

/// Relative path to the generation-exported health manifest inside a system closure.
const HEALTH_UNITS_REL_PATH: &str = "etc/deploy-agent/health-units.json";

/// Legacy relative path to the generation-exported critical-units list.
const CRITICAL_UNITS_REL_PATH: &str = "etc/deploy-agent/critical-units.json";

/// Filename storing locally rejected closure records inside `state_dir`.
const REJECTED_CLOSURES_FILE: &str = "rejected-closures.json";

/// `systemctl show --property=...` keys queried for unit health and restart detection.
pub const SYSTEMCTL_SHOW_PROPERTIES: &str = "Id,LoadState,Type,ActiveState,SubState,Result,ExecMainStatus,RemainAfterExit,NRestarts,MainPID,InvocationID";

const fn default_soak_secs() -> u64 {
    DEFAULT_SOAK_SECS
}

/// Per-service entry exported inside `health-units.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatefulUnitSpec {
    pub unit: String,
    #[serde(default)]
    pub external_mount_deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soak_secs: Option<u64>,
}

/// Generation-exported manifest describing watched units, soak window, and UNAS host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthManifest {
    #[serde(default = "default_soak_secs")]
    pub soak_secs: u64,
    #[serde(default)]
    pub unas_host: Option<String>,
    #[serde(default)]
    pub critical_units: Vec<String>,
    #[serde(default)]
    pub stateful_units: Vec<StatefulUnitSpec>,
}

/// Deduplicated unit entry merged from `critical_units` and `stateful_units`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedUnit {
    pub unit: String,
    pub external_mount_deps: Vec<String>,
    pub soak_secs: Option<u64>,
}

impl HealthManifest {
    /// Merge `critical_units` and `stateful_units`, letting `stateful_units` override metadata.
    #[must_use]
    pub fn watched_units(&self) -> Vec<WatchedUnit> {
        let mut out: Vec<WatchedUnit> = Vec::new();
        for unit in &self.critical_units {
            if !out.iter().any(|existing| existing.unit == *unit) {
                out.push(WatchedUnit {
                    unit: unit.clone(),
                    external_mount_deps: Vec::new(),
                    soak_secs: None,
                });
            }
        }
        for spec in &self.stateful_units {
            if let Some(existing) = out.iter_mut().find(|entry| entry.unit == spec.unit) {
                existing
                    .external_mount_deps
                    .clone_from(&spec.external_mount_deps);
                existing.soak_secs = spec.soak_secs;
            } else {
                out.push(WatchedUnit {
                    unit: spec.unit.clone(),
                    external_mount_deps: spec.external_mount_deps.clone(),
                    soak_secs: spec.soak_secs,
                });
            }
        }
        out
    }
}

/// Load `<store_path>/etc/deploy-agent/health-units.json`, falling back to `critical-units.json`.
///
/// Returns `Ok(None)` when neither manifest exists (for older generations).
///
/// # Errors
/// Returns an error if an existing manifest cannot be read or parsed as valid JSON.
pub fn read_target_health_manifest(
    store_path: impl AsRef<Path>,
    default_soak_secs: u64,
) -> anyhow::Result<Option<HealthManifest>> {
    let base = store_path.as_ref();
    let health_path = base.join(HEALTH_UNITS_REL_PATH);
    match std::fs::read_to_string(&health_path) {
        Ok(contents) => {
            let manifest = serde_json::from_str::<HealthManifest>(&contents)
                .with_context(|| format!("parse health manifest {}", health_path.display()))?;
            return Ok(Some(manifest));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(anyhow::Error::new(err)
                .context(format!("read health manifest {}", health_path.display())));
        }
    }

    let legacy_path = base.join(CRITICAL_UNITS_REL_PATH);
    match std::fs::read_to_string(&legacy_path) {
        Ok(contents) => {
            let critical_units =
                serde_json::from_str::<Vec<String>>(&contents).with_context(|| {
                    format!("parse legacy critical units {}", legacy_path.display())
                })?;
            Ok(Some(HealthManifest {
                soak_secs: default_soak_secs,
                unas_host: None,
                critical_units,
                stateful_units: Vec::new(),
            }))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow::Error::new(err).context(format!(
            "read legacy critical units {}",
            legacy_path.display()
        ))),
    }
}

/// Parsed systemd properties for a single unit from `systemctl show`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitHealthRecord {
    pub unit: String,
    pub load_state: String,
    pub unit_type: String,
    pub active_state: String,
    pub sub_state: String,
    pub result: String,
    pub exec_main_status: i32,
    pub remain_after_exit: bool,
    pub n_restarts: u64,
    pub main_pid: u64,
    pub invocation_id: String,
}

impl UnitHealthRecord {
    /// Return whether systemd considers this unit loaded.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.load_state == "loaded"
    }

    /// Return whether this unit satisfies the healthy steady-state predicate.
    ///
    /// Unloaded units are ignored. Completed non-`RemainAfterExit` `oneshot` units count as healthy
    /// when `inactive`/`dead` with `Result=success` and `ExecMainStatus=0`.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        if !self.is_loaded() {
            return true;
        }
        if self.active_state == "active"
            && matches!(self.sub_state.as_str(), "running" | "listening" | "exited")
        {
            return true;
        }
        self.unit_type == "oneshot"
            && !self.remain_after_exit
            && self.active_state == "inactive"
            && self.sub_state == "dead"
            && self.result == "success"
            && self.exec_main_status == 0
    }

    /// Return whether this unit restarted or changed invocation/PID relative to `anchor`.
    #[must_use]
    pub fn has_restarted_since(&self, anchor: &Self) -> bool {
        if self.n_restarts != anchor.n_restarts {
            return true;
        }
        if self.unit_type == "oneshot" {
            return false;
        }
        if self.invocation_id != anchor.invocation_id {
            return true;
        }
        !self.unit.ends_with(".socket") && self.main_pid != anchor.main_pid
    }

    /// Convert this unit record into a wire-level [`TriggerUnit`] diagnostic entry.
    #[must_use]
    pub fn to_trigger_unit(
        &self,
        initial_restarts: Option<u64>,
        baseline_unhealthy: bool,
    ) -> TriggerUnit {
        let restart_delta =
            initial_restarts.map_or(0, |start| self.n_restarts.saturating_sub(start));
        TriggerUnit {
            unit: self.unit.clone(),
            active_state: self.active_state.clone(),
            sub_state: self.sub_state.clone(),
            result: self.result.clone(),
            restart_delta,
            baseline_unhealthy,
        }
    }
}

/// Parse blank-line-separated `systemctl show` output into unit health records.
#[must_use]
pub fn parse_systemctl_show(output: &str) -> Vec<UnitHealthRecord> {
    let mut records = Vec::new();
    let mut current = UnitHealthRecord::default();
    let flush = |rec: &mut UnitHealthRecord, out: &mut Vec<UnitHealthRecord>| {
        if rec.unit.is_empty() {
            *rec = UnitHealthRecord::default();
        } else {
            out.push(std::mem::take(rec));
        }
    };

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush(&mut current, &mut records);
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "Id" => value.clone_into(&mut current.unit),
            "LoadState" => value.clone_into(&mut current.load_state),
            "Type" => value.clone_into(&mut current.unit_type),
            "ActiveState" => value.clone_into(&mut current.active_state),
            "SubState" => value.clone_into(&mut current.sub_state),
            "Result" => value.clone_into(&mut current.result),
            "ExecMainStatus" => current.exec_main_status = value.parse().unwrap_or(0),
            "RemainAfterExit" => current.remain_after_exit = value == "yes",
            "NRestarts" => current.n_restarts = value.parse().unwrap_or(0),
            "MainPID" => current.main_pid = value.parse().unwrap_or(0),
            "InvocationID" => value.clone_into(&mut current.invocation_id),
            _ => {}
        }
    }
    flush(&mut current, &mut records);
    records
}

/// Observed state of an external mount and its paired `.automount` unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountUnitSnapshot {
    pub mount_path: String,
    pub automount_loaded: bool,
    pub automount_active: bool,
    pub mount_loaded: bool,
    pub mount_active_state: String,
    pub mount_result: String,
}

/// Combined probe output used to distinguish external storage outages from local faults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalMountProbe {
    pub tcp_reachable: Option<bool>,
    pub failed_stat_paths: Vec<String>,
    pub mounts: Vec<MountUnitSnapshot>,
}

/// Return an outage reason if every failing unit depends on an external mount that is unhealthy.
///
/// An idle `inactive` `.mount` with `Result=success` paired with an `active` `.automount` is
/// treated as healthy so lazy automounts never suppress genuine local failures.
#[must_use]
pub fn classify_external_mount_outage(
    failing_units: &[TriggerUnit],
    watched: &[WatchedUnit],
    probe: &ExternalMountProbe,
) -> Option<String> {
    if failing_units.is_empty() {
        return None;
    }
    let all_have_external_deps = failing_units.iter().all(|failing| {
        watched
            .iter()
            .find(|w| w.unit == failing.unit)
            .is_some_and(|w| !w.external_mount_deps.is_empty())
    });
    if !all_have_external_deps {
        return None;
    }
    if probe.tcp_reachable == Some(false) {
        return Some("external NFS endpoint port 2049 is unreachable".to_owned());
    }
    if !probe.failed_stat_paths.is_empty() {
        return Some(format!(
            "external mount stat failed or timed out: {}",
            probe.failed_stat_paths.join(", ")
        ));
    }
    for mount in &probe.mounts {
        if mount.automount_loaded && !mount.automount_active {
            return Some(format!(
                "automount unit is inactive or failed for {}",
                mount.mount_path
            ));
        }
        let mount_unhealthy = mount.mount_loaded
            && (matches!(mount.mount_active_state.as_str(), "failed" | "activating")
                || (mount.mount_active_state == "inactive"
                    && !mount.mount_result.is_empty()
                    && mount.mount_result != "success"));
        if mount_unhealthy {
            return Some(format!(
                "external mount {} unhealthy (state={}, result={})",
                mount.mount_path, mount.mount_active_state, mount.mount_result
            ));
        }
    }
    None
}

/// Persisted record of a closure rejected locally after a non-external rollback failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedClosureRecord {
    pub store_path: String,
    pub deployment_id: u64,
    pub rejected_at: i64,
    pub reason: String,
    #[serde(default)]
    pub failed_stage: Option<FailedRollbackStage>,
}

/// Path to `<state_dir>/rejected-closures.json`.
#[must_use]
pub fn rejected_closures_path(state_dir: &Path) -> PathBuf {
    state_dir.join(REJECTED_CLOSURES_FILE)
}

/// Read unexpired entries from `rejected-closures.json`, failing open on missing or corrupt files.
#[must_use]
pub fn read_rejected_closures(state_dir: &Path, now: i64) -> Vec<RejectedClosureRecord> {
    let path = rejected_closures_path(state_dir);
    let records: Vec<RejectedClosureRecord> =
        match deploy_recovery::read_json_bounded_no_symlink(&path, MAX_REJECTED_CLOSURES_BYTES) {
            Ok(records) => records,
            Err(deploy_recovery::RecoveryError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Vec::new();
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %format!("{err:#}"),
                    "ignoring unreadable or corrupt rejected-closures.json"
                );
                return Vec::new();
            }
        };
    records
        .into_iter()
        .filter(|rec| now.saturating_sub(rec.rejected_at) <= REJECTED_CLOSURE_TTL_SECS)
        .collect()
}

/// Look up an unexpired local rejection record for `store_path`.
#[must_use]
pub fn find_rejected_closure(
    state_dir: &Path,
    store_path: &str,
    now: i64,
) -> Option<RejectedClosureRecord> {
    read_rejected_closures(state_dir, now)
        .into_iter()
        .find(|rec| rec.store_path == store_path)
}

/// Atomically record (or refresh) a rejected closure while enforcing the 64-entry / 90-day caps.
///
/// # Errors
/// Returns an error if persisting `rejected-closures.json` fails.
pub fn record_rejected_closure(
    state_dir: &Path,
    record: RejectedClosureRecord,
) -> anyhow::Result<()> {
    let mut records = read_rejected_closures(state_dir, record.rejected_at);
    records.retain(|existing| existing.store_path != record.store_path);
    records.push(record);
    records.sort_by_key(|rec| rec.rejected_at);
    if records.len() > MAX_REJECTED_CLOSURES {
        let drop_count = records.len() - MAX_REJECTED_CLOSURES;
        records.drain(..drop_count);
    }
    let path = rejected_closures_path(state_dir);
    deploy_recovery::write_json_atomic(&path, &records)
        .with_context(|| format!("write rejected closures {}", path.display()))
}

/// Remove `store_path` from `rejected-closures.json` if present (called strictly on `Succeeded`).
///
/// # Errors
/// Returns an error if updating `rejected-closures.json` fails.
pub fn clear_rejected_closure(state_dir: &Path, store_path: &str, now: i64) -> anyhow::Result<()> {
    let path = rejected_closures_path(state_dir);
    if !path.exists() {
        return Ok(());
    }
    let mut records = read_rejected_closures(state_dir, now);
    let before = records.len();
    records.retain(|existing| existing.store_path != store_path);
    if records.len() == before {
        return Ok(());
    }
    deploy_recovery::write_json_atomic(&path, &records)
        .with_context(|| format!("clear rejected closure {}", path.display()))
}

/// List sorted `forensic-*` snapshot directory names inside `snapshots_dir`.
#[must_use]
pub fn scan_forensic_snapshots(snapshots_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(snapshots_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(FORENSIC_SNAPSHOT_PREFIX))
        .collect();
    names.sort();
    names
}
