use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use fs_err as fs;
use serde::{Deserialize, Serialize};
use tempfile::Builder as TempFileBuilder;

const STATE_FILE_MODE: u32 = 0o600;

#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReconcilerState {
    #[serde(default)]
    pub client_secrets: BTreeMap<String, SecretRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SecretRecord {
    pub secret_id: String,
    pub sha256: String,
}

pub fn load(path: impl AsRef<Path>) -> Result<ReconcilerState> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(ReconcilerState::default());
    }
    let raw = fs::read_to_string(path)?;
    serde_json::from_str(&raw).with_context(|| format!("failed to parse state {}", path.display()))
}

pub fn save(path: impl AsRef<Path>, state: &ReconcilerState) -> Result<()> {
    let path = path.as_ref();
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut temp = TempFileBuilder::new()
        .prefix(".provision-state.")
        .tempfile_in(parent)
        .with_context(|| format!("failed to create temp state file in {}", parent.display()))?;
    serde_json::to_writer_pretty(&mut temp, state).context("failed to serialize state")?;
    temp.write_all(b"\n")
        .context("failed to write trailing newline to state")?;
    temp.as_file()
        .sync_all()
        .context("failed to sync temp state file")?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(STATE_FILE_MODE))
        .with_context(|| format!("failed to set mode 0600 on {}", temp.path().display()))?;
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to persist state file {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn missing_state_defaults_and_round_trips_with_private_mode() {
        let tmp = TempDir::new().expect("tempdir");
        let path = tmp.path().join("nested/state.json");

        assert_eq!(
            load(&path).expect("load missing"),
            ReconcilerState::default()
        );

        let mut state = ReconcilerState::default();
        state.client_secrets.insert(
            "hydra".to_owned(),
            SecretRecord {
                secret_id: "sec-1".to_owned(),
                sha256: "abc".to_owned(),
            },
        );
        save(&path, &state).expect("save state");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, STATE_FILE_MODE);
        assert_eq!(load(&path).expect("reload state"), state);
    }
}
