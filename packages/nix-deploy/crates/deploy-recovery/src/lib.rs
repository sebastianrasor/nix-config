//! Shared state-recovery ABI types, snapshot validation, and atomic JSON helpers.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;

/// Schema version for `recovery-handoff.json`.
pub const SCHEMA_VERSION: u32 = 1;

/// Supported Stage-1 initrd recovery protocol version.
pub const INITRD_RECOVERY_VERSION: u32 = 1;

/// Maximum permitted size in bytes when reading `recovery-handoff.json`.
pub const MAX_HANDOFF_BYTES: u64 = 64 * 1024;

/// Starting sequence number reserved for post-reboot recovery log replay chunks.
///
/// Chunks with `seq >= RECOVERY_LOG_SEQ_BASE` receive a dedicated tail budget above the
/// regular per-deployment switch log limit so diagnostics survive noisy failed switches.
pub const RECOVERY_LOG_SEQ_BASE: u64 = 1_000_000;

/// Maximum trailing bytes of `recovery-logs/<id>.log` replayed on handshake.
pub const MAX_RECOVERY_LOG_TAIL_BYTES: usize = 128 * 1024;

/// Fixed Btrfs subvolume holding rollback-eligible mutable system state.
pub const STATE_SUBVOL: &str = "@state";

/// Fixed Btrfs subvolume holding deployment `pre-*`, `restoring-*`, and `forensic-*` snapshots.
pub const SNAPSHOTS_SUBVOL: &str = "@snapshots";

/// Fixed Btrfs subvolume holding excluded system state, logs, and `nix-deploy` state.
pub const SYSTEM_SUBVOL: &str = "@system";

/// Relative path from the Btrfs top-level (`subvolid=5`) to `recovery-handoff.json`.
pub const HANDOFF_REL_PATH: &str = "@system/var/lib/deploy-agent/recovery-handoff.json";

/// Relative path from the Btrfs top-level (`subvolid=5`) to persisted recovery logs.
pub const RECOVERY_LOGS_REL_DIR: &str = "@system/var/lib/deploy-agent/recovery-logs";

/// Snapshot name prefix for pre-switch read-only `@state` captures.
pub const PRE_SNAPSHOT_PREFIX: &str = "pre-";

/// Snapshot name prefix for writable staging clones swapped into `@state`.
pub const RESTORING_SNAPSHOT_PREFIX: &str = "restoring-";

/// Snapshot name prefix for preserved post-failure mutated `@state` trees.
pub const FORENSIC_SNAPSHOT_PREFIX: &str = "forensic-";

/// Errors returned by shared recovery validation and persistence helpers.
#[derive(Debug, Error)]
pub enum RecoveryError {
    #[error("I/O error on {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("JSON error on {}: {source}", path.display())]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("refusing symlink at {}", path.display())]
    SymlinkRejected { path: PathBuf },
    #[error("file {} exceeds size limit of {limit} bytes", path.display())]
    FileTooLarge { path: PathBuf, limit: u64 },
    #[error("invalid snapshot name {0:?}")]
    InvalidSnapshotName(String),
}

/// Lifecycle state stored inside `recovery-handoff.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HandoffState {
    InFlight,
    Pending,
    Applying,
    Applied,
    Failed { reason: String },
}

/// Classification of a failed rollback outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailedRollbackStage {
    StateRestoredButUnhealthy,
    RestoreFailedStateMutated,
    InitrdHookNotExecuted,
    AbandonedInFlight,
    ExternalMountOutage,
    InitrdCapabilityMissing,
    BootRevertFailed,
    StateRecoveryDisabled,
}

impl FailedRollbackStage {
    /// Canonical `snake_case` identifier used in JSON, SQLite, and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StateRestoredButUnhealthy => "state_restored_but_unhealthy",
            Self::RestoreFailedStateMutated => "restore_failed_state_mutated",
            Self::InitrdHookNotExecuted => "initrd_hook_not_executed",
            Self::AbandonedInFlight => "abandoned_in_flight",
            Self::ExternalMountOutage => "external_mount_outage",
            Self::InitrdCapabilityMissing => "initrd_capability_missing",
            Self::BootRevertFailed => "boot_revert_failed",
            Self::StateRecoveryDisabled => "state_recovery_disabled",
        }
    }

    /// Short human-readable label for CLI output, web views, and Check Runs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StateRestoredButUnhealthy => "state restored but unhealthy",
            Self::RestoreFailedStateMutated => "restore failed (state mutated)",
            Self::InitrdHookNotExecuted => "initrd hook not executed",
            Self::AbandonedInFlight => "abandoned in flight",
            Self::ExternalMountOutage => "external mount outage",
            Self::InitrdCapabilityMissing => "initrd capability missing",
            Self::BootRevertFailed => "boot revert failed",
            Self::StateRecoveryDisabled => "state recovery disabled",
        }
    }
}

impl fmt::Display for FailedRollbackStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Observed health telemetry for a unit that triggered rollback or recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerUnit {
    pub unit: String,
    #[serde(default)]
    pub active_state: String,
    #[serde(default)]
    pub sub_state: String,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub restart_delta: u64,
    #[serde(default)]
    pub baseline_unhealthy: bool,
}

/// Structured summary of rollback diagnostics and state-recovery actions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverySummary {
    #[serde(default)]
    pub state_restored: bool,
    #[serde(default)]
    pub failed_stage: Option<FailedRollbackStage>,
    #[serde(default)]
    pub snapshot_created_at: Option<i64>,
    #[serde(default)]
    pub restored_at: Option<i64>,
    #[serde(default)]
    pub trigger_units: Vec<TriggerUnit>,
    #[serde(default)]
    pub rewound_scope: Option<String>,
    #[serde(default)]
    pub external_drift_note: Option<String>,
    #[serde(default)]
    pub forensic_snapshot: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Durable one-shot handoff record shared between Stage-2 `deploy-agent` and Stage-1 initrd.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryHandoff {
    pub schema_version: u32,
    pub deployment_id: u64,
    pub store_path: String,
    pub previous_path: String,
    pub pre_snapshot: String,
    pub forensic_snapshot: String,
    pub snapshot_created_at: i64,
    #[serde(default)]
    pub pre_reboot_boot_id: Option<String>,
    #[serde(default)]
    pub initrd_boot_id: Option<String>,
    #[serde(default)]
    pub restored_at: Option<i64>,
    pub state: HandoffState,
    #[serde(default)]
    pub trigger_units: Vec<TriggerUnit>,
    #[serde(default)]
    pub baseline_unhealthy_units: Vec<String>,
    #[serde(default)]
    pub previous_manifest_units: Vec<String>,
}

/// Validate a snapshot reference against `@snapshots/<expected_prefix><ascii-digits>`.
///
/// Rejects path traversal, extra slashes, empty suffixes, and leading `+` or non-digit bytes.
///
/// # Errors
/// Returns [`RecoveryError::InvalidSnapshotName`] if `name` does not match the strict format.
pub fn validate_snapshot_name(name: &str, expected_prefix: &str) -> Result<(), RecoveryError> {
    let valid = name
        .strip_prefix("@snapshots/")
        .and_then(|rest| rest.strip_prefix(expected_prefix))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    if valid {
        Ok(())
    } else {
        Err(RecoveryError::InvalidSnapshotName(name.to_owned()))
    }
}

/// Resolve the parent directory for atomic writes, treating bare filenames as `.`.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Atomically serialize `value` as JSON to `path` with file and parent-directory `fsync`.
///
/// # Errors
/// Returns [`RecoveryError::Io`] or [`RecoveryError::Json`] if directory creation,
/// serialization, syncing, or persisting fails.
pub fn write_json_atomic<T: Serialize + ?Sized>(
    path: impl AsRef<Path>,
    value: &T,
) -> Result<(), RecoveryError> {
    let dest = path.as_ref();
    let parent = parent_dir(dest);
    fs::create_dir_all(parent).map_err(|source| RecoveryError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let payload = serde_json::to_vec(value).map_err(|source| RecoveryError::Json {
        path: dest.to_path_buf(),
        source,
    })?;
    let mut tmp = NamedTempFile::new_in(parent).map_err(|source| RecoveryError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    tmp.write_all(&payload)
        .and_then(|()| tmp.flush())
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|source| RecoveryError::Io {
            path: dest.to_path_buf(),
            source,
        })?;
    tmp.persist(dest).map_err(|err| RecoveryError::Io {
        path: dest.to_path_buf(),
        source: err.error,
    })?;
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|source| RecoveryError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    Ok(())
}

#[cfg(all(
    unix,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86")
))]
const O_NOFOLLOW: i32 = 0o400_000;
#[cfg(all(unix, target_os = "linux", target_arch = "aarch64"))]
const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(all(unix, target_os = "macos"))]
const O_NOFOLLOW: i32 = 0x0100;

#[cfg(all(unix, target_os = "linux"))]
const ELOOP: i32 = 40;
#[cfg(all(unix, target_os = "macos"))]
const ELOOP: i32 = 62;

/// Open `path` without following symlinks and deserialize JSON bounded to `max_bytes`.
///
/// # Errors
/// Returns [`RecoveryError::SymlinkRejected`] for symlinks, [`RecoveryError::FileTooLarge`]
/// when the file exceeds `max_bytes`, or [`RecoveryError::Io`] / [`RecoveryError::Json`].
pub fn read_json_bounded_no_symlink<T: DeserializeOwned>(
    path: impl AsRef<Path>,
    max_bytes: u64,
) -> Result<T, RecoveryError> {
    let target = path.as_ref();
    let mut opts = OpenOptions::new();
    opts.read(true);

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;

        opts.custom_flags(O_NOFOLLOW);
        opts.open(target).map_err(|source| {
            if source.raw_os_error() == Some(ELOOP) {
                RecoveryError::SymlinkRejected {
                    path: target.to_path_buf(),
                }
            } else {
                RecoveryError::Io {
                    path: target.to_path_buf(),
                    source,
                }
            }
        })?
    };

    #[cfg(not(unix))]
    let file = {
        let meta = fs::symlink_metadata(target).map_err(|source| RecoveryError::Io {
            path: target.to_path_buf(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(RecoveryError::SymlinkRejected {
                path: target.to_path_buf(),
            });
        }
        opts.open(target).map_err(|source| RecoveryError::Io {
            path: target.to_path_buf(),
            source,
        })?
    };

    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| RecoveryError::Io {
            path: target.to_path_buf(),
            source,
        })?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(RecoveryError::FileTooLarge {
            path: target.to_path_buf(),
            limit: max_bytes,
        });
    }
    serde_json::from_slice(&buf).map_err(|source| RecoveryError::Json {
        path: target.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_name_validation() {
        for good in [
            ("@snapshots/pre-0", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-42", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/forensic-12345", FORENSIC_SNAPSHOT_PREFIX),
            ("@snapshots/restoring-7", RESTORING_SNAPSHOT_PREFIX),
        ] {
            assert!(
                validate_snapshot_name(good.0, good.1).is_ok(),
                "expected {:?} to be accepted",
                good.0
            );
        }

        for (bad, prefix) in [
            ("pre-42", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-+42", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre--42", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-42/extra", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-../42", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/forensic-42", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-42 ", PRE_SNAPSHOT_PREFIX),
            ("@snapshots/pre-4a", PRE_SNAPSHOT_PREFIX),
            ("", PRE_SNAPSHOT_PREFIX),
        ] {
            assert!(
                matches!(
                    validate_snapshot_name(bad, prefix),
                    Err(RecoveryError::InvalidSnapshotName(_))
                ),
                "expected {bad:?} to be rejected for prefix {prefix:?}"
            );
        }
    }

    #[test]
    fn handoff_states_and_failed_stages_round_trip() {
        let states = [
            HandoffState::InFlight,
            HandoffState::Pending,
            HandoffState::Applying,
            HandoffState::Applied,
            HandoffState::Failed {
                reason: "btrfs_sync_failed".to_owned(),
            },
        ];
        for state in states {
            let handoff = RecoveryHandoff {
                schema_version: SCHEMA_VERSION,
                deployment_id: 9,
                store_path: "/nix/store/next".to_owned(),
                previous_path: "/nix/store/prev".to_owned(),
                pre_snapshot: "@snapshots/pre-9".to_owned(),
                forensic_snapshot: "@snapshots/forensic-9".to_owned(),
                snapshot_created_at: 1_700_000_000,
                pre_reboot_boot_id: Some("boot-a".to_owned()),
                initrd_boot_id: Some("boot-b".to_owned()),
                restored_at: Some(1_700_000_045),
                state,
                trigger_units: vec![TriggerUnit {
                    unit: "postgresql.service".to_owned(),
                    active_state: "failed".to_owned(),
                    sub_state: "failed".to_owned(),
                    result: "exit-code".to_owned(),
                    restart_delta: 2,
                    baseline_unhealthy: false,
                }],
                baseline_unhealthy_units: vec!["legacy.service".to_owned()],
                previous_manifest_units: vec!["postgresql.service".to_owned()],
            };
            let json = serde_json::to_string(&handoff).expect("serialize handoff");
            let parsed: RecoveryHandoff = serde_json::from_str(&json).expect("deserialize handoff");
            assert_eq!(parsed, handoff);
        }

        let failed_stages = [
            FailedRollbackStage::StateRestoredButUnhealthy,
            FailedRollbackStage::RestoreFailedStateMutated,
            FailedRollbackStage::InitrdHookNotExecuted,
            FailedRollbackStage::AbandonedInFlight,
            FailedRollbackStage::ExternalMountOutage,
            FailedRollbackStage::InitrdCapabilityMissing,
            FailedRollbackStage::BootRevertFailed,
            FailedRollbackStage::StateRecoveryDisabled,
        ];
        for stage in failed_stages {
            assert_ne!(stage.label(), "");
            assert_eq!(stage.to_string(), stage.as_str());
            let json = serde_json::to_string(&stage).expect("serialize stage");
            let parsed: FailedRollbackStage = serde_json::from_str(&json).expect("parse stage");
            assert_eq!(parsed, stage);
        }

        let default_summary: RecoverySummary =
            serde_json::from_str("{}").expect("empty summary defaults");
        assert_eq!(default_summary, RecoverySummary::default());
    }

    #[test]
    fn write_and_read_json_atomic_bounds_and_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("nested/handoff.json");
        let summary = RecoverySummary {
            state_restored: true,
            failed_stage: Some(FailedRollbackStage::StateRestoredButUnhealthy),
            forensic_snapshot: Some("@snapshots/forensic-12".to_owned()),
            ..RecoverySummary::default()
        };
        write_json_atomic(&path, &summary).expect("atomic write");
        let loaded: RecoverySummary =
            read_json_bounded_no_symlink(&path, MAX_HANDOFF_BYTES).expect("bounded read");
        assert_eq!(loaded, summary);

        let err = read_json_bounded_no_symlink::<RecoverySummary>(&path, 8).unwrap_err();
        assert!(matches!(err, RecoveryError::FileTooLarge { limit: 8, .. }));

        assert_eq!(parent_dir(Path::new("handoff.json")), Path::new("."));

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.json");
            std::os::unix::fs::symlink(&path, &link).expect("create symlink");
            let err = read_json_bounded_no_symlink::<RecoverySummary>(&link, MAX_HANDOFF_BYTES)
                .unwrap_err();
            assert!(matches!(err, RecoveryError::SymlinkRejected { .. }));
        }
    }
}
