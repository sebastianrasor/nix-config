use std::{
    collections::BTreeSet,
    io::Write,
    num::NonZeroUsize,
    os::unix::fs::{OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use fs_err as fs;
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use walkdir::WalkDir;

use crate::{
    publish::{
        DIR_MODE_PRIVATE, DIR_MODE_SERVED, FIRMWARE_FILENAME, ensure_dir, is_up_to_date, md5_file,
        prune_stale, publish_artifact,
    },
    types::{
        BaseUrl, BuildOutcome, BuildSummary, ChipFamily, DeviceName, DeviceSpec, FirmwareVersion,
        FleetSecrets, Manifest, ManifestBuild, ManifestOta, StorageSidecar, TargetSelection,
        UrlToken,
    },
};

const STAGED_CA_CERT_NAME: &str = "isrg-roots.pem";
const STAGED_EMPORIA_DIR_NAME: &str = "emporia-vue-components";
const SECRETS_YAML_MODE: u32 = 0o600;

/// Inputs required to run a declarative `ESPHome` fleet build.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub config_dir: PathBuf,
    pub secrets_file: PathBuf,
    pub token_file: PathBuf,
    pub base_url: BaseUrl,
    pub output_dir: PathBuf,
    pub work_dir: PathBuf,
    pub esphome_bin: PathBuf,
    pub ca_cert_path: PathBuf,
    pub emporia_vue_components_dir: PathBuf,
    pub toolchain_id: String,
    pub selection: TargetSelection,
    pub jobs: Option<NonZeroUsize>,
}

/// Reads and validates the URL-safe capability token from `path`.
///
/// # Errors
///
/// Returns an error without echoing the token value if reading or validation fails.
pub fn read_token(path: impl AsRef<Path>) -> Result<UrlToken> {
    let raw = fs::read_to_string(path.as_ref())?;
    raw.trim().parse()
}

/// Reads and validates `ESPHome` secrets JSON from `path`.
///
/// # Errors
///
/// Returns an error without echoing secret values if reading or parsing fails.
pub fn read_secrets(path: impl AsRef<Path>) -> Result<FleetSecrets> {
    let raw = fs::read_to_string(path.as_ref())?;
    FleetSecrets::from_json(&raw)
}

/// Lists all top-level device YAML files in `config_dir`, sorted by device name.
///
/// # Errors
///
/// Returns an error if `config_dir` cannot be read or contains duplicate device stems.
pub fn discover_devices(config_dir: impl AsRef<Path>) -> Result<Vec<DeviceSpec>> {
    let mut devices = Vec::new();
    let mut seen = BTreeSet::new();

    for entry in fs::read_dir(config_dir.as_ref())? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|value| value.to_str()) else {
            continue;
        };
        if !matches!(ext, "yaml" | "yml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            bail!("device config path {} has a non-UTF-8 stem", path.display());
        };
        if stem == "secrets" {
            continue;
        }
        let name: DeviceName = stem.parse()?;
        if !seen.insert(name.clone()) {
            bail!("duplicate device config for {name}");
        }
        devices.push(DeviceSpec {
            name,
            config_file: path,
        });
    }

    devices.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(devices)
}

fn update_frame(hasher: &mut Sha256, tag: &[u8], payload: &[u8]) {
    hasher.update(tag);
    hasher.update((payload.len() as u64).to_be_bytes());
    hasher.update(payload);
}

/// Computes the deterministic per-device input hash over toolchain, YAML, `common/`, and secrets.
///
/// # Errors
///
/// Returns an error if reading any input file or serializing secrets fails.
pub fn hash_device_inputs(
    config_dir: impl AsRef<Path>,
    spec: &DeviceSpec,
    toolchain_id: &str,
    secrets: &FleetSecrets,
    manifest_url: &SecretString,
) -> Result<FirmwareVersion> {
    let config_dir = config_dir.as_ref();
    let mut hasher = Sha256::new();

    update_frame(&mut hasher, b"toolchain\0", toolchain_id.as_bytes());
    update_frame(&mut hasher, b"device-name\0", spec.name.as_str().as_bytes());

    let device_bytes = fs::read(&spec.config_file)?;
    update_frame(&mut hasher, b"device-yaml\0", &device_bytes);

    let common_dir = config_dir.join("common");
    if common_dir.is_dir() {
        let mut files = Vec::new();
        for entry in WalkDir::new(&common_dir).follow_links(false) {
            let entry = entry.with_context(|| format!("walking {}", common_dir.display()))?;
            if entry.file_type().is_dir() {
                continue;
            }
            if !entry.file_type().is_file() {
                bail!(
                    "expected regular file under {}, found {}",
                    common_dir.display(),
                    entry.path().display()
                );
            }
            let rel = entry
                .path()
                .strip_prefix(&common_dir)
                .with_context(|| format!("stripping prefix {}", common_dir.display()))?
                .to_path_buf();
            files.push((rel, entry.into_path()));
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));

        for (rel, path) in files {
            let bytes = fs::read(&path)?;
            update_frame(
                &mut hasher,
                b"common-path\0",
                rel.as_os_str().as_encoded_bytes(),
            );
            update_frame(&mut hasher, b"common-body\0", &bytes);
        }
    }

    let secrets_json = secrets.to_device_json(Some(manifest_url))?;
    update_frame(&mut hasher, b"secrets\0", &secrets_json);

    let digest = hasher.finalize();
    let mut prefix = [0u8; 4];
    prefix.copy_from_slice(&digest[..4]);
    Ok(FirmwareVersion::from_bytes(prefix))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry.with_context(|| format!("walking {}", src.display()))?;
        let rel = entry
            .path()
            .strip_prefix(src)
            .with_context(|| format!("stripping prefix {}", src.display()))?;
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &target)?;
        } else {
            bail!(
                "unsupported entry type in config tree: {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn stage_config(
    cfg: &RunConfig,
    spec: &DeviceSpec,
    secrets: &FleetSecrets,
    manifest_url: &SecretString,
) -> Result<(TempDir, PathBuf)> {
    let stage = TempDir::new().context("creating temporary config staging directory")?;
    ensure_dir(stage.path(), DIR_MODE_PRIVATE)?;

    let config_filename = spec.file_name()?;
    let staged_yaml = stage.path().join(config_filename);
    fs::copy(&spec.config_file, &staged_yaml)?;

    let common_src = cfg.config_dir.join("common");
    if common_src.is_dir() {
        copy_dir_recursive(&common_src, &stage.path().join("common"))?;
    }

    fs::copy(&cfg.ca_cert_path, stage.path().join(STAGED_CA_CERT_NAME))?;
    symlink(
        &cfg.emporia_vue_components_dir,
        stage.path().join(STAGED_EMPORIA_DIR_NAME),
    )
    .with_context(|| {
        format!(
            "symlinking Emporia Vue components from {}",
            cfg.emporia_vue_components_dir.display()
        )
    })?;

    let secrets_path = stage.path().join("secrets.yaml");
    let secrets_json = secrets.to_device_json(Some(manifest_url))?;
    let mut secrets_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(SECRETS_YAML_MODE)
        .open(&secrets_path)
        .with_context(|| format!("creating staged secrets file {}", secrets_path.display()))?;
    secrets_file
        .write_all(&secrets_json)
        .with_context(|| format!("writing staged secrets file {}", secrets_path.display()))?;

    Ok((stage, staged_yaml))
}

struct CompiledArtifact {
    path: PathBuf,
    bytes: u64,
    sidecar: StorageSidecar,
}

fn compile_device(
    cfg: &RunConfig,
    spec: &DeviceSpec,
    version: FirmwareVersion,
    secrets: &FleetSecrets,
    manifest_url: &SecretString,
) -> Result<CompiledArtifact> {
    let (_stage, staged_yaml) = stage_config(cfg, spec, secrets, manifest_url)?;
    let config_filename = spec.file_name()?;

    let data_dir = cfg.work_dir.join("esphome-data").join(spec.name.as_str());
    let home_dir = cfg.work_dir.join("home");
    let xdg_cache_dir = cfg.work_dir.join("xdg-cache");
    let component_cache_dir = cfg.work_dir.join("idf-component-cache");
    for dir in [&data_dir, &home_dir, &xdg_cache_dir, &component_cache_dir] {
        ensure_dir(dir, DIR_MODE_PRIVATE)?;
    }

    let mut command = Command::new(&cfg.esphome_bin);
    command
        .args([
            "-s",
            "firmware_version",
            &version.to_string(),
            "-s",
            "ca_cert_path",
            STAGED_CA_CERT_NAME,
            "-s",
            "emporia_vue_components_dir",
            STAGED_EMPORIA_DIR_NAME,
            "compile",
        ])
        .arg(&staged_yaml)
        .env("ESPHOME_DATA_DIR", &data_dir)
        .env("SOURCE_DATE_EPOCH", version.source_date_epoch().to_string())
        .env("HOME", &home_dir)
        .env("XDG_CACHE_HOME", &xdg_cache_dir)
        .env("IDF_COMPONENT_CACHE_PATH", &component_cache_dir);
    if let Some(jobs) = cfg.jobs {
        command.env("IDF_PY_BUILD_JOBS", jobs.get().to_string());
    }

    let status = command
        .status()
        .with_context(|| format!("spawning {}", cfg.esphome_bin.display()))?;
    if !status.success() {
        bail!(
            "esphome compile failed for {} with status {status}",
            spec.name
        );
    }

    let mut sidecar_name = config_filename.to_os_string();
    sidecar_name.push(".json");
    let sidecar_path = data_dir.join("storage").join(sidecar_name);
    let sidecar_raw = fs::read_to_string(&sidecar_path)?;
    let sidecar: StorageSidecar = serde_json::from_str(&sidecar_raw)
        .with_context(|| format!("parsing ESPHome storage sidecar {}", sidecar_path.display()))?;

    let build_root = sidecar
        .build_path
        .clone()
        .unwrap_or_else(|| data_dir.join("build").join(&sidecar.name));
    let firmware_path = build_root.join("build").join(FIRMWARE_FILENAME);
    let meta = fs::metadata(&firmware_path)?;
    if !meta.is_file() || meta.len() == 0 {
        bail!(
            "compiled firmware {} is missing or empty",
            firmware_path.display()
        );
    }

    Ok(CompiledArtifact {
        path: firmware_path,
        bytes: meta.len(),
        sidecar,
    })
}

fn select_devices<'a>(
    discovered: &'a [DeviceSpec],
    selection: &TargetSelection,
) -> Result<Vec<&'a DeviceSpec>> {
    match selection {
        TargetSelection::All => Ok(discovered.iter().collect()),
        TargetSelection::Only(requested) => requested
            .iter()
            .map(|name| {
                discovered
                    .iter()
                    .find(|spec| &spec.name == name)
                    .with_context(|| format!("unknown device {name}"))
            })
            .collect(),
    }
}

fn build_device(
    cfg: &RunConfig,
    token: &UrlToken,
    token_dir: &Path,
    spec: &DeviceSpec,
    secrets: &FleetSecrets,
) -> Result<BuildOutcome> {
    let manifest_url = token.manifest_url(&cfg.base_url, &spec.name);
    let version = hash_device_inputs(
        &cfg.config_dir,
        spec,
        &cfg.toolchain_id,
        secrets,
        &manifest_url,
    )?;
    let device_dir = token_dir.join(spec.name.as_str());

    if is_up_to_date(&device_dir, version) {
        tracing::info!(device = %spec.name, version = %version, outcome = "skipped", "device firmware already up to date");
        return Ok(BuildOutcome::Skipped);
    }

    tracing::info!(device = %spec.name, version = %version, "compiling device firmware");
    let artifact = compile_device(cfg, spec, version, secrets, &manifest_url)?;
    let chip_family = ChipFamily::from_esp_platform(&artifact.sidecar.esp_platform)?;
    let md5 = md5_file(&artifact.path)?;
    let summary = artifact
        .sidecar
        .esphome_version
        .as_deref()
        .map(|ver| format!("ESPHome {ver} ({version})"));

    let manifest = Manifest {
        name: artifact.sidecar.display_name().to_owned(),
        version,
        builds: vec![ManifestBuild {
            chip_family,
            ota: ManifestOta {
                path: FIRMWARE_FILENAME.to_owned(),
                md5,
                summary,
            },
        }],
    };
    publish_artifact(&device_dir, &artifact.path, &manifest, version)?;

    tracing::info!(
        device = %spec.name,
        version = %version,
        chip_family = ?chip_family,
        bytes = artifact.bytes,
        outcome = "published",
        "published device firmware"
    );
    Ok(BuildOutcome::Published)
}

/// Discovers, builds, publishes, and (for full runs) prunes `ESPHome` fleet firmware.
///
/// # Errors
///
/// Returns an error if inputs are invalid, compilation fails, or publishing/pruning fails.
pub fn run(cfg: &RunConfig) -> Result<BuildSummary> {
    let token = read_token(&cfg.token_file)?;
    let secrets = read_secrets(&cfg.secrets_file)?;
    let discovered = discover_devices(&cfg.config_dir)?;
    if discovered.is_empty() {
        bail!("no device YAML files found in {}", cfg.config_dir.display());
    }
    let selected = select_devices(&discovered, &cfg.selection)?;

    ensure_dir(&cfg.output_dir, DIR_MODE_SERVED)?;
    ensure_dir(&cfg.work_dir, DIR_MODE_PRIVATE)?;
    let token_dir = token.join_under(&cfg.output_dir);
    ensure_dir(&token_dir, DIR_MODE_SERVED)?;

    let mut summary = BuildSummary::default();
    for spec in selected {
        match build_device(cfg, &token, &token_dir, spec, &secrets)? {
            BuildOutcome::Skipped => summary.skipped.push(spec.name.clone()),
            BuildOutcome::Published => summary.published.push(spec.name.clone()),
        }
    }

    if matches!(cfg.selection, TargetSelection::All) {
        let active: BTreeSet<DeviceName> = discovered.into_iter().map(|spec| spec.name).collect();
        let report = prune_stale(&cfg.output_dir, &token, &active)?;
        if report.removed_devices > 0 || report.removed_tokens > 0 {
            tracing::info!(
                removed_devices = report.removed_devices,
                removed_tokens = report.removed_tokens,
                "pruned stale firmware entries"
            );
        }
    }

    Ok(summary)
}
