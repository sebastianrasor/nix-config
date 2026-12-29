use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, bail};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

/// Inclusive lower bound for deterministic `SOURCE_DATE_EPOCH` timestamps (`2024-01-01T00:00:00Z`).
const EPOCH_BASE_2024_01_01: u64 = 1_704_067_200;
/// Exclusive upper bound (`2027-01-01T00:00:00Z`), giving a 3-year window for reproducible builds.
const EPOCH_END_2027_01_01: u64 = 1_798_761_600;
const EPOCH_SPAN_3Y: u64 = EPOCH_END_2027_01_01 - EPOCH_BASE_2024_01_01;

const VERSION_PREFIX: &str = "sha-";

/// URL-safe secret capability token scoping the published OTA directory.
///
/// The raw value is redacted from `Debug` output and kept encapsulated so callers
/// never log it accidentally.
#[derive(Clone)]
pub struct UrlToken(SecretString);

impl UrlToken {
    /// Parses a raw token after verifying it is non-empty and contains only `[A-Za-z0-9_-]`.
    ///
    /// # Errors
    ///
    /// Returns an error without echoing the token value if validation fails.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() {
            bail!("URL token must not be empty");
        }
        if !raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            bail!("URL token must contain only ASCII letters, digits, '-' or '_'");
        }
        Ok(Self(SecretString::from(raw.to_owned())))
    }

    /// Joins this token as a single path component under `root`.
    #[must_use]
    pub fn join_under(&self, root: impl AsRef<Path>) -> PathBuf {
        root.as_ref().join(self.0.expose_secret())
    }

    /// Returns `true` when `dir_name` matches this token's exact path component.
    #[must_use]
    pub fn matches_dir_name(&self, dir_name: &OsStr) -> bool {
        dir_name == OsStr::new(self.0.expose_secret())
    }

    /// Builds the secret per-device manifest URL (`<base>/<token>/<device>/manifest.json`).
    #[must_use]
    pub fn manifest_url(&self, base_url: &BaseUrl, device: &DeviceName) -> SecretString {
        SecretString::from(format!(
            "{}/{}/{}/manifest.json",
            base_url.as_str(),
            self.0.expose_secret(),
            device.as_str()
        ))
    }
}

/// Validated HTTP(S) origin/prefix serving OTA directories without query, fragment, or userinfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl(String);

impl BaseUrl {
    /// Parses a base URL, accepting only `http`/`https` with a host and no userinfo/query/fragment.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` is not a valid base URL.
    pub fn parse(raw: &str) -> Result<Self> {
        let parsed = Url::parse(raw).with_context(|| format!("invalid base URL {raw:?}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("base URL scheme must be http or https");
        }
        if parsed.host_str().is_none() {
            bail!("base URL must include a host");
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("base URL must not include userinfo");
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            bail!("base URL must not include a query or fragment");
        }
        Ok(Self(parsed.as_str().trim_end_matches('/').to_owned()))
    }

    /// Returns the normalized base URL without any trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for BaseUrl {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl fmt::Display for BaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for UrlToken {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for UrlToken {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

impl fmt::Debug for UrlToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UrlToken([REDACTED])")
    }
}

/// Validated single-segment `ESPHome` device stem (YAML basename without extension).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceName(String);

impl DeviceName {
    /// Parses a device name, rejecting `"secrets"`, empty strings, dotfiles, and path separators.
    ///
    /// # Errors
    ///
    /// Returns an error describing why `raw` is not a safe device name.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() {
            bail!("device name must not be empty");
        }
        if raw == "secrets" {
            bail!("device name must not be \"secrets\"");
        }
        if raw.starts_with('.') || raw.contains(['/', '\\', '\0']) {
            bail!("device name {raw:?} must be a single non-hidden path component");
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the validated device name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for DeviceName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DeviceName {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for DeviceName {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

/// Discovered top-level `ESPHome` device configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSpec {
    pub name: DeviceName,
    pub config_file: PathBuf,
}

impl DeviceSpec {
    /// Returns the config file's basename (for example `garage-door.yaml`).
    ///
    /// # Errors
    ///
    /// Returns an error if `config_file` has no terminal file name component.
    pub fn file_name(&self) -> Result<&OsStr> {
        self.config_file.file_name().with_context(|| {
            format!(
                "device config {} has no file name",
                self.config_file.display()
            )
        })
    }
}

/// Per-device firmware version derived from the first 4 bytes of its SHA-256 input digest.
///
/// Formatted as `sha-<8 lowercase hex>` so Home Assistant's `AwesomeVersion` uses `UNKNOWN`
/// strategy (treating every mismatch as updatable) and avoids `_` which `ESPHomeUpdateEntity`
/// splits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FirmwareVersion([u8; 4]);

impl FirmwareVersion {
    /// Constructs a firmware version from the leading 4 bytes of a digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    /// Derives a deterministic `SOURCE_DATE_EPOCH` inside 2024–2026 from this version's bytes.
    #[must_use]
    pub const fn source_date_epoch(self) -> u64 {
        EPOCH_BASE_2024_01_01 + (u32::from_be_bytes(self.0) as u64) % EPOCH_SPAN_3Y
    }
}

impl fmt::Display for FirmwareVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(VERSION_PREFIX)?;
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for FirmwareVersion {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let Some(hex_part) = s.strip_prefix(VERSION_PREFIX) else {
            bail!("firmware version {s:?} must start with {VERSION_PREFIX:?}");
        };
        if hex_part.len() != 8
            || !hex_part
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            bail!("firmware version {s:?} must end with 8 lowercase hex digits");
        }
        let mut bytes = [0u8; 4];
        hex::decode_to_slice(hex_part, &mut bytes)
            .with_context(|| format!("decoding hex in firmware version {s:?}"))?;
        Ok(Self(bytes))
    }
}

impl Serialize for FirmwareVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FirmwareVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Key/value `ESPHome` secrets loaded from JSON with redacted `Debug` output.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct FleetSecrets(BTreeMap<String, SecretString>);

impl FleetSecrets {
    /// Parses a JSON object mapping secret names to string values.
    ///
    /// # Errors
    ///
    /// Returns an error without echoing secret values if parsing fails, the object is empty,
    /// or the reserved `firmware_manifest_url` key is already present.
    pub fn from_json(raw: &str) -> Result<Self> {
        let parsed: Self = serde_json::from_str(raw)
            .map_err(|_| anyhow::anyhow!("secrets file must be a JSON object of string values"))?;
        if parsed.0.is_empty() {
            bail!("secrets file must contain at least one entry");
        }
        if parsed.0.contains_key("firmware_manifest_url") {
            bail!("secrets file must not define reserved key \"firmware_manifest_url\"");
        }
        Ok(parsed)
    }

    /// Serializes secrets as deterministic, key-sorted JSON suitable for `ESPHome`'s `secrets.yaml`,
    /// injecting the computed per-device `firmware_manifest_url`.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails.
    pub fn to_device_json(&self, manifest_url: Option<&SecretString>) -> Result<Vec<u8>> {
        let mut plain: BTreeMap<&str, &str> = self
            .0
            .iter()
            .map(|(k, v)| (k.as_str(), v.expose_secret()))
            .collect();
        if let Some(url) = manifest_url {
            plain.insert("firmware_manifest_url", url.expose_secret());
        }
        serde_json::to_vec(&plain).context("serializing canonical secrets JSON")
    }
}

impl fmt::Debug for FleetSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FleetSecrets")
            .field("count", &self.0.len())
            .finish()
    }
}

/// ESP32 chip family identifiers matching `ESPHome` 2026.12.1 `VARIANT_FRIENDLY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChipFamily {
    #[serde(rename = "ESP32")]
    Esp32,
    #[serde(rename = "ESP32-C2")]
    Esp32C2,
    #[serde(rename = "ESP32-C3")]
    Esp32C3,
    #[serde(rename = "ESP32-C5")]
    Esp32C5,
    #[serde(rename = "ESP32-C6")]
    Esp32C6,
    #[serde(rename = "ESP32-C61")]
    Esp32C61,
    #[serde(rename = "ESP32-H2")]
    Esp32H2,
    #[serde(rename = "ESP32-H4")]
    Esp32H4,
    #[serde(rename = "ESP32-H21")]
    Esp32H21,
    #[serde(rename = "ESP32-P4")]
    Esp32P4,
    #[serde(rename = "ESP32-S2")]
    Esp32S2,
    #[serde(rename = "ESP32-S3")]
    Esp32S3,
    #[serde(rename = "ESP32-S31")]
    Esp32S31,
}

impl ChipFamily {
    /// Parses `ESPHome`'s unhyphenated `esp_platform` storage string (for example `"ESP32C6"`).
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` is not a supported ESP32 variant.
    pub fn from_esp_platform(raw: &str) -> Result<Self> {
        match raw {
            "ESP32" => Ok(Self::Esp32),
            "ESP32C2" => Ok(Self::Esp32C2),
            "ESP32C3" => Ok(Self::Esp32C3),
            "ESP32C5" => Ok(Self::Esp32C5),
            "ESP32C6" => Ok(Self::Esp32C6),
            "ESP32C61" => Ok(Self::Esp32C61),
            "ESP32H2" => Ok(Self::Esp32H2),
            "ESP32H4" => Ok(Self::Esp32H4),
            "ESP32H21" => Ok(Self::Esp32H21),
            "ESP32P4" => Ok(Self::Esp32P4),
            "ESP32S2" => Ok(Self::Esp32S2),
            "ESP32S3" => Ok(Self::Esp32S3),
            "ESP32S31" => Ok(Self::Esp32S31),
            _ => bail!("unsupported esp_platform value {raw:?}"),
        }
    }
}

/// Subset of `ESPHome`'s `<data_dir>/storage/<config>.json` sidecar consumed after compilation.
#[derive(Debug, Deserialize)]
pub struct StorageSidecar {
    pub name: String,
    pub friendly_name: Option<String>,
    pub esphome_version: Option<String>,
    pub esp_platform: String,
    pub build_path: Option<PathBuf>,
}

impl StorageSidecar {
    /// Returns the human-friendly display name, falling back to `name` when unset or blank.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.friendly_name
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(&self.name)
    }
}

/// OTA update manifest consumed by `ESPHome`'s `http_request` update component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,
    pub version: FirmwareVersion,
    pub builds: Vec<ManifestBuild>,
}

/// Per-chip build entry inside [`Manifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestBuild {
    pub chip_family: ChipFamily,
    pub ota: ManifestOta,
}

/// OTA binary reference inside [`ManifestBuild`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestOta {
    pub path: String,
    pub md5: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Which discovered devices a run should build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSelection {
    All,
    Only(Vec<DeviceName>),
}

/// Result of processing a single device during a build run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildOutcome {
    Skipped,
    Published,
}

/// Aggregate outcome of a fleet build run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BuildSummary {
    pub published: Vec<DeviceName>,
    pub skipped: Vec<DeviceName>,
}
