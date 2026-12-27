//! Shared data models persisted in NATS KV and returned by GitHub/Hydra.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Deployment metadata stored in `deploy_meta/dep_<id>` and `deploy_meta/host_<host>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployMeta {
    pub host: Option<String>,
    pub rev: Option<String>,
    pub store_path: Option<String>,
    pub build_id: Option<u64>,
    pub req_build_id: Option<u64>,
    pub runlog_uuid: Option<String>,
    pub log_url: Option<String>,
    pub environment_url: Option<String>,
    pub deployment_id: Option<u64>,
    pub active_deployment_id: Option<u64>,
    pub check_run_id: Option<u64>,
    pub check_run_completed: bool,
    pub last_check_key: Option<String>,
    pub queued_at: Option<i64>,
    pub timed_out: bool,
}

impl DeployMeta {
    /// Return the effective active deployment ID, falling back to the original ID.
    #[must_use]
    pub fn effective_deployment_id(&self, fallback: u64) -> u64 {
        self.active_deployment_id
            .filter(|&id| id != 0)
            .or(self.deployment_id)
            .unwrap_or(fallback)
    }

    /// Return a non-empty `log_url` if set.
    #[must_use]
    pub fn non_empty_log_url(&self) -> Option<&str> {
        self.log_url.as_deref().filter(|s| !s.is_empty())
    }

    /// Return a non-empty `environment_url` if set.
    #[must_use]
    pub fn non_empty_environment_url(&self) -> Option<&str> {
        self.environment_url.as_deref().filter(|s| !s.is_empty())
    }
}

/// Deploy switch log entry stored in `deploy_logs/<host>_<deployment_id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployLog {
    pub host: Option<String>,
    pub store_path: Option<String>,
    pub previous_path: Option<String>,
    pub phase: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub diff: Option<String>,
    pub log: Option<String>,
}

/// A successful `nixosConfigurations.<host>` build extracted from Hydra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBuild {
    pub host: String,
    pub build_id: u64,
    pub store_path: String,
}

/// Parsed NATS `status/<host>` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusUpdate {
    pub state: String,
    pub store_path: String,
    pub deployment_id: Option<u64>,
    pub build_id: Option<u64>,
}

/// Output payload for a GitHub Check Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckOutput {
    pub title: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Parse a non-empty ASCII-digit string into a `u64`.
#[must_use]
pub fn parse_digits(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// Parse a non-negative integer from a JSON value (int or all-digit string, never bool).
#[must_use]
pub fn parse_json_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(num) => num.as_u64(),
        Value::String(text) => parse_digits(text),
        _ => None,
    }
}

/// Serde deserializer accepting non-negative JSON ints or all-digit strings (never bool).
///
/// # Errors
/// Returns a deserialization error only when the underlying JSON stream is malformed.
pub fn deserialize_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(parse_json_u64(
        Option::<Value>::deserialize(deserializer)?.as_ref(),
    ))
}
