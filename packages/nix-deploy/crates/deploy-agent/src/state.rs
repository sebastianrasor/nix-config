//! Durable deployment state helpers and system symlink readers.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use deploy_protocol::PhaseReport;
use serde::Serialize;
use tempfile::NamedTempFile;

const ACTIVE_DEPLOYMENT_FILE: &str = "active-deployment.json";
const PENDING_REPORTS_DIR: &str = "pending-reports";

fn atomic_write_json<T: Serialize>(
    dir: &Path,
    dest: &Path,
    value: &T,
    label: &str,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create state dir {}", dir.display()))?;
    let payload = serde_json::to_vec(value).with_context(|| format!("serialize {label}"))?;
    let mut tmp = NamedTempFile::new_in(dir)
        .with_context(|| format!("create temp file in {}", dir.display()))?;
    tmp.write_all(&payload)
        .and_then(|()| tmp.flush())
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("write {label} temp file"))?;
    tmp.persist(dest)
        .map_err(|err| err.error)
        .with_context(|| format!("persist {label} {}", dest.display()))?;
    Ok(())
}

/// Path to the persisted active deployment ID marker inside `state_dir`.
#[must_use]
pub fn active_deployment_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ACTIVE_DEPLOYMENT_FILE)
}

/// Atomically persist the active `deployment_id` in `<state_dir>/active-deployment.json`.
///
/// # Errors
/// Returns an error if creating `state_dir`, serializing, syncing, or persisting fails.
pub fn write_active_deployment(state_dir: &Path, deployment_id: u64) -> anyhow::Result<()> {
    let dest = active_deployment_path(state_dir);
    atomic_write_json(state_dir, &dest, &deployment_id, "active deployment")
}

/// Read `<state_dir>/active-deployment.json` if present and valid.
#[must_use]
pub fn read_active_deployment(state_dir: &Path) -> Option<u64> {
    let raw = std::fs::read(active_deployment_path(state_dir)).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Remove `<state_dir>/active-deployment.json` if present.
pub fn remove_active_deployment(state_dir: &Path) {
    let _ = std::fs::remove_file(active_deployment_path(state_dir));
}

/// Directory storing per-deployment durable completion reports inside `state_dir`.
#[must_use]
pub fn pending_reports_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(PENDING_REPORTS_DIR)
}

/// Path to the durable pending completion report for `deployment_id`.
#[must_use]
pub fn pending_report_path(state_dir: &Path, deployment_id: u64) -> PathBuf {
    pending_reports_dir(state_dir).join(format!("{deployment_id}.json"))
}

/// Atomically persist `report` to `<state_dir>/pending-reports/<id>.json`.
///
/// # Errors
/// Returns an error if creating the directory, serializing, syncing, or persisting fails.
pub fn write_pending_report(state_dir: &Path, report: &PhaseReport) -> anyhow::Result<()> {
    let dir = pending_reports_dir(state_dir);
    let dest = pending_report_path(state_dir, report.deployment_id);
    atomic_write_json(&dir, &dest, report, "pending report")
}

/// List all valid pending reports under `<state_dir>/pending-reports`, sorted by `deployment_id`.
#[must_use]
pub fn list_pending_reports(state_dir: &Path) -> Vec<PhaseReport> {
    let Ok(entries) = std::fs::read_dir(pending_reports_dir(state_dir)) else {
        return Vec::new();
    };
    let mut reports: Vec<PhaseReport> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                return None;
            }
            let raw = std::fs::read(path).ok()?;
            serde_json::from_slice(&raw).ok()
        })
        .collect();
    reports.sort_by_key(|r| r.deployment_id);
    reports
}

/// Read `<state_dir>/pending-reports/<id>.json` if present and valid.
#[must_use]
pub fn read_pending_report(state_dir: &Path, deployment_id: u64) -> Option<PhaseReport> {
    let raw = std::fs::read(pending_report_path(state_dir, deployment_id)).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Remove `<state_dir>/pending-reports/<id>.json` if present.
pub fn remove_pending_report(state_dir: &Path, deployment_id: u64) {
    let _ = std::fs::remove_file(pending_report_path(state_dir, deployment_id));
}

/// Resolve a system profile symlink such as `/run/current-system`.
#[must_use]
pub fn read_system_link(path: impl AsRef<Path>) -> Option<String> {
    std::fs::canonicalize(path)
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
}

/// Find the highest-numbered NixOS system profile generation differing from `current`
/// strictly below the active generation matching `current`.
///
/// If `current` matches multiple generation numbers (e.g. after a rollback appended a new
/// link), the lowest matching number is used so repeated rollbacks do not oscillate back to
/// the failed generation. If `current` is absent from `profiles_dir`, falls back to the
/// highest-numbered differing generation.
#[must_use]
pub fn find_previous_generation(profiles_dir: &Path, current: &str) -> Option<String> {
    let entries = std::fs::read_dir(profiles_dir).ok()?;
    let mut gens: Vec<(u64, String)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let num = name
                .strip_prefix("system-")?
                .strip_suffix("-link")?
                .parse::<u64>()
                .ok()?;
            let target = read_system_link(entry.path())?;
            Some((num, target))
        })
        .collect();
    gens.sort_by_key(|(num, _)| *num);
    let active_gen = gens
        .iter()
        .find(|(_, target)| target == current)
        .map(|(num, _)| *num);
    gens.into_iter()
        .rev()
        .find(|(num, target)| target != current && active_gen.is_none_or(|active| *num < active))
        .map(|(_, path)| path)
}
