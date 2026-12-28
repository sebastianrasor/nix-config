//! Two-tier event-driven Home Assistant anomaly monitoring daemon.

pub mod alerts;
pub mod clearance;
pub mod coalescer;
pub mod config;
pub mod daemon;
pub mod filter;
pub mod journal;
pub mod ops;
pub mod rules;
pub mod state;
pub mod storage;
pub mod tier1;
pub mod tier2;
pub mod watch_tracker;
pub mod watchdog;
pub mod ws_client;

use std::borrow::Cow;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::Builder;
use url::Url;

/// Strongly-typed alert severity ordered from least to most severe.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    None,
    Info,
    Warning,
    Critical,
}

impl Severity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    /// Returns `true` when this severity warrants sending an alert (`Info` or higher).
    #[must_use]
    pub const fn is_alertable(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Parse a severity label, falling back to `Info` when `alert` is true or `None` otherwise.
    #[must_use]
    pub fn parse_lossy(raw: &str, alert: bool) -> Self {
        raw.trim()
            .parse()
            .unwrap_or(if alert { Self::Info } else { Self::None })
    }
}

/// Error returned when parsing an unrecognized [`Severity`] label.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown severity '{0}'")]
pub struct ParseSeverityError(pub String);

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Severity {
    type Err = ParseSeverityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "info" => Ok(Self::Info),
            "warning" => Ok(Self::Warning),
            "critical" => Ok(Self::Critical),
            other => Err(ParseSeverityError(other.to_owned())),
        }
    }
}

/// Install the `ring` rustls crypto provider as process default if none is configured yet.
///
/// Intentionally uses `ring` (matching sibling crates) to avoid `aws-lc-sys` / `CMake` build deps.
pub fn install_crypto_provider() {
    #[expect(
        deprecated,
        reason = "intentionally use ring (matching sibling crates) to avoid aws-lc-sys/CMake build deps"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Build the shared `reqwest::Client` with standard connect timeout.
///
/// # Errors
///
/// Returns `reqwest::Error` if TLS or HTTP client initialization fails.
pub fn build_http_client() -> Result<reqwest::Client, reqwest::Error> {
    install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
}

/// Convert a Unix timestamp in seconds (`f64`) to a UTC [`DateTime`].
#[must_use]
pub fn datetime_from_unix_secs(ts: f64) -> Option<DateTime<Utc>> {
    let dur = Duration::try_from_secs_f64(ts).ok()?;
    let secs = i64::try_from(dur.as_secs()).ok()?;
    DateTime::from_timestamp(secs, dur.subsec_nanos())
}

/// Convert a UTC [`DateTime`] to a Unix timestamp in seconds (`f64`).
#[must_use]
pub fn unix_secs(dt: DateTime<Utc>) -> f64 {
    dt.signed_duration_since(DateTime::UNIX_EPOCH)
        .as_seconds_f64()
}

/// Format a UTC [`DateTime`] using the local timezone.
#[must_use]
pub fn format_local_time(dt: DateTime<Utc>, fmt: &str) -> String {
    dt.with_timezone(&Local).format(fmt).to_string()
}

/// Format a JSON scalar as text without allocating for string values.
pub(crate) fn json_scalar_to_str(value: &Value) -> Cow<'_, str> {
    match value {
        Value::Null => Cow::Borrowed("null"),
        Value::Bool(true) => Cow::Borrowed("true"),
        Value::Bool(false) => Cow::Borrowed("false"),
        Value::String(s) => Cow::Borrowed(s.as_str()),
        other => Cow::Owned(other.to_string()),
    }
}

/// Truncate `text` to at most `max_bytes` UTF-8 bytes without splitting a scalar value.
#[must_use]
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    &text[..text.floor_char_boundary(max_bytes)]
}

/// Truncate `text` to at most `max_chars` Unicode scalar values.
#[must_use]
pub fn truncate_chars(text: &str, max_chars: usize) -> &str {
    text.char_indices()
        .nth(max_chars)
        .map_or(text, |(idx, _)| &text[..idx])
}

pub(crate) fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    if max_chars <= 3 {
        return truncate_chars(text, max_chars).to_owned();
    }
    let keep = max_chars - 3;
    let mut keep_end = None;
    let mut overflow = false;
    for (idx, (byte_pos, _)) in text.char_indices().enumerate() {
        if idx == keep {
            keep_end = Some(byte_pos);
        }
        if idx == max_chars {
            overflow = true;
            break;
        }
    }
    if !overflow {
        return text.to_owned();
    }
    let prefix = keep_end.map_or(text, |end| &text[..end]);
    format!("{}...", prefix.trim_end())
}

pub(crate) fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) const DERIVED_TEMP_SUBSTRINGS: &[&str] = &[
    "dew_point",
    "heat_index",
    "wind_chill",
    "apparent_temperature",
];

pub(crate) fn is_fridge_or_freezer_door(entity_id: &str) -> bool {
    entity_id.ends_with("_fridge_door") || entity_id.ends_with("_freezer_door")
}

pub(crate) fn entity_domain(entity_id: &str) -> &str {
    entity_id.split_once('.').map_or(entity_id, |(dom, _)| dom)
}

pub(crate) fn entity_object_id(entity_id: &str) -> &str {
    entity_id.split_once('.').map_or(entity_id, |(_, obj)| obj)
}

pub(crate) fn format_bullets(items: &[String]) -> String {
    if items.is_empty() {
        return "(none)".to_owned();
    }
    items
        .iter()
        .map(|item| format!("- {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn format_str_list(items: &[String], empty: &str) -> String {
    if items.is_empty() {
        empty.to_owned()
    } else {
        items.join(", ")
    }
}

pub(crate) fn append_url_path(base: &Url, suffix: &str) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    let path = format!("{}{suffix}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url
}

/// Atomically write `contents` to `path` via a sibling [`tempfile::NamedTempFile`].
pub(crate) fn write_atomic(
    path: impl AsRef<Path>,
    contents: &[u8],
    mode: Option<u32>,
) -> io::Result<()> {
    let path = path.as_ref();
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut builder = Builder::new();
    builder.prefix(".ha-monitor-");
    if let Some(bits) = mode {
        builder.permissions(fs::Permissions::from_mode(bits));
    }
    let mut tmp = builder.tempfile_in(dir)?;
    tmp.write_all(contents)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}
