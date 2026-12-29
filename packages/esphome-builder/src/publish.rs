use std::{
    collections::BTreeSet,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result};
use fs_err as fs;
use md5::{Digest, Md5};
use tempfile::NamedTempFile;

use crate::types::{DeviceName, FirmwareVersion, Manifest, UrlToken};

pub const FIRMWARE_FILENAME: &str = "firmware.ota.bin";
pub const MANIFEST_FILENAME: &str = "manifest.json";
pub const VERSION_FILENAME: &str = "version.txt";

pub const DIR_MODE_SERVED: u32 = 0o750;
pub const DIR_MODE_PRIVATE: u32 = 0o700;
pub const FILE_MODE_SERVED: u32 = 0o640;

const DIGEST_BUF_LEN: usize = 65_536;

/// Counts of stale entries removed during pruning.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneReport {
    pub removed_devices: usize,
    pub removed_tokens: usize,
}

/// Ensures `path` exists as a directory with exact Unix `mode` bits.
///
/// # Errors
///
/// Returns an error if creating the directory or setting its permissions fails.
pub fn ensure_dir(path: impl AsRef<Path>, mode: u32) -> Result<()> {
    let path = path.as_ref();
    fs::create_dir_all(path)?;
    fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Computes the lowercase hexadecimal MD5 digest of `path` using streaming reads.
///
/// # Errors
///
/// Returns an error if opening or reading `path` fails.
pub fn md5_file(path: impl AsRef<Path>) -> Result<String> {
    let mut file = fs::File::open(path.as_ref())?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; DIGEST_BUF_LEN];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn write_atomic(
    dst: &Path,
    mode: u32,
    write_fn: impl FnOnce(&mut std::fs::File) -> Result<()>,
) -> Result<()> {
    let parent = dst
        .parent()
        .with_context(|| format!("destination {} has no parent directory", dst.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temp file in {}", parent.display()))?;
    write_fn(temp.as_file_mut())?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("syncing temp file for {}", dst.display()))?;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on temp file for {}", dst.display()))?;
    temp.persist(dst)
        .map_err(|err| err.error)
        .with_context(|| format!("persisting {}", dst.display()))?;
    Ok(())
}

/// Returns `true` when `device_dir` already holds a complete, digest-verified artifact
/// matching `expected`.
#[must_use]
pub fn is_up_to_date(device_dir: impl AsRef<Path>, expected: FirmwareVersion) -> bool {
    let dir = device_dir.as_ref();
    let Ok(version_raw) = fs::read_to_string(dir.join(VERSION_FILENAME)) else {
        return false;
    };
    if version_raw.trim().parse::<FirmwareVersion>().ok() != Some(expected) {
        return false;
    }

    let Ok(manifest_raw) = fs::read_to_string(dir.join(MANIFEST_FILENAME)) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<Manifest>(&manifest_raw) else {
        return false;
    };
    if manifest.version != expected {
        return false;
    }

    let fw_path = dir.join(FIRMWARE_FILENAME);
    let Ok(meta) = fs::metadata(&fw_path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }

    let Some(build) = manifest.builds.first() else {
        return false;
    };
    md5_file(&fw_path).is_ok_and(|actual| actual == build.ota.md5)
}

/// Atomically publishes `firmware.ota.bin`, `manifest.json`, and `version.txt` in that order.
///
/// Writing `version.txt` last ensures an interrupted publish is rebuilt on the next run.
///
/// # Errors
///
/// Returns an error if copying, serializing, syncing, or renaming any artifact fails.
pub fn publish_artifact(
    device_dir: impl AsRef<Path>,
    firmware_src: impl AsRef<Path>,
    manifest: &Manifest,
    version: FirmwareVersion,
) -> Result<()> {
    let dir = device_dir.as_ref();
    ensure_dir(dir, DIR_MODE_SERVED)?;

    let firmware_src = firmware_src.as_ref();
    write_atomic(&dir.join(FIRMWARE_FILENAME), FILE_MODE_SERVED, |dst| {
        let mut src = fs::File::open(firmware_src)?;
        std::io::copy(&mut src, dst)
            .with_context(|| format!("copying firmware from {}", firmware_src.display()))?;
        Ok(())
    })?;

    let mut manifest_bytes =
        serde_json::to_vec_pretty(manifest).context("serializing OTA manifest")?;
    manifest_bytes.push(b'\n');
    write_atomic(&dir.join(MANIFEST_FILENAME), FILE_MODE_SERVED, |dst| {
        dst.write_all(&manifest_bytes).context("writing manifest")
    })?;

    let version_bytes = format!("{version}\n");
    write_atomic(&dir.join(VERSION_FILENAME), FILE_MODE_SERVED, |dst| {
        dst.write_all(version_bytes.as_bytes())
            .context("writing version marker")
    })?;

    Ok(())
}

fn remove_entry(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Removes obsolete device directories under the active token and sibling token directories
/// from previous rotations.
///
/// # Errors
///
/// Returns an error if reading or deleting entries under `output_dir` fails. Error messages
/// omit raw token names.
pub fn prune_stale(
    output_dir: impl AsRef<Path>,
    token: &UrlToken,
    active_devices: &BTreeSet<DeviceName>,
) -> Result<PruneReport> {
    let output_dir = output_dir.as_ref();
    if !output_dir.exists() {
        return Ok(PruneReport::default());
    }

    let mut report = PruneReport::default();
    for entry in fs::read_dir(output_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !token.matches_dir_name(&name) {
            remove_entry(&entry.path()).map_err(|_| {
                anyhow::anyhow!(
                    "failed to remove stale token entry in {}",
                    output_dir.display()
                )
            })?;
            report.removed_tokens += 1;
        }
    }

    let token_dir = token.join_under(output_dir);
    if !token_dir.exists() {
        return Ok(report);
    }

    for entry in fs::read_dir(&token_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let keep = name
            .to_str()
            .and_then(|s| s.parse::<DeviceName>().ok())
            .is_some_and(|device| active_devices.contains(&device));
        if !keep {
            remove_entry(&entry.path())
                .with_context(|| format!("removing stale device entry {}", name.display()))?;
            report.removed_devices += 1;
        }
    }

    Ok(report)
}
