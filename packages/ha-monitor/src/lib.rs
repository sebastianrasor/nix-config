//! Two-tier event-driven Home Assistant anomaly monitoring daemon.

pub mod alerts;
pub mod coalescer;
pub mod config;
pub mod daemon;
pub mod filter;
pub mod ops;
pub mod rules;
pub mod state;
pub mod storage;
pub mod tier1;
pub mod tier2;
pub mod watchdog;
pub mod ws_client;

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tempfile::Builder;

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

/// Convert a Unix timestamp in seconds (`f64`) to a UTC [`DateTime`].
#[must_use]
pub fn datetime_from_unix_secs(ts: f64) -> Option<DateTime<Utc>> {
    if !ts.is_finite() {
        return None;
    }
    let secs = ts.floor();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Unix timestamps in seconds fit within i64 range"
    )]
    let whole = secs as i64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "fractional seconds (ts - floor(ts)) are in [0, 1), so nanos are in [0, 1e9]"
    )]
    let nanos = ((ts - secs) * 1_000_000_000.0).round() as u32;
    let (adj_secs, adj_nanos) = if nanos >= 1_000_000_000 {
        (whole + 1, 0)
    } else {
        (whole, nanos)
    };
    DateTime::from_timestamp(adj_secs, adj_nanos)
}

/// Current Unix timestamp in seconds as `f64`.
#[must_use]
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Recursively return a copy of `value` with all JSON object keys sorted lexicographically.
///
/// Used when persisting `journal.jsonl` so output matches Python's
/// `json.dumps(..., sort_keys=True)` even with `serde_json`'s `preserve_order` enabled.
#[must_use]
pub fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let sorted: Map<String, Value> = keys
                .into_iter()
                .map(|k| (k.clone(), sort_json_value(&map[k])))
                .collect();
            Value::Object(sorted)
        }
        other => other.clone(),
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
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    format!(
        "{}...",
        truncate_chars(text, max_chars.saturating_sub(3)).trim_end()
    )
}

pub(crate) fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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

pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Atomically write `contents` to `path` via a sibling [`tempfile::NamedTempFile`].
pub(crate) fn write_atomic(path: &Path, contents: &[u8], mode: Option<u32>) -> io::Result<()> {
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
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}
