//! Shared data models persisted in NATS KV and returned by GitHub/Hydra.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// NATS `JetStream` KV buckets shared with `nixos-modules/system/deploy.nix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bucket {
    Configs,
    Status,
    DeployMeta,
    DeployLogs,
}

impl Bucket {
    /// Return the wire name of this KV bucket.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Configs => "configs",
            Self::Status => "status",
            Self::DeployMeta => "deploy_meta",
            Self::DeployLogs => "deploy_logs",
        }
    }
}

impl fmt::Display for Bucket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// GitHub Deployment status state (outgoing and incoming; tolerant of future GitHub states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentState {
    Queued,
    InProgress,
    Success,
    Failure,
    Inactive,
    Error,
    Pending,
    #[serde(other)]
    Other,
}

impl DeploymentState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Inactive => "inactive",
            Self::Error => "error",
            Self::Pending => "pending",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for DeploymentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outgoing GitHub Check Run status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckRunStatus {
    Queued,
    InProgress,
    Completed,
}

/// Outgoing GitHub Check Run conclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckRunConclusion {
    Success,
    Failure,
    Skipped,
}

/// Subset of NATS `status/<host>` states that produce GitHub updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionableState {
    InProgress,
    Success,
    Failure,
}

impl ActionableState {
    #[must_use]
    pub fn from_nats_state(state: &str) -> Option<Self> {
        match state {
            "in_progress" => Some(Self::InProgress),
            "succeeded" => Some(Self::Success),
            "failed" => Some(Self::Failure),
            _ => None,
        }
    }

    #[must_use]
    pub const fn deployment_state(self) -> DeploymentState {
        match self {
            Self::InProgress => DeploymentState::InProgress,
            Self::Success => DeploymentState::Success,
            Self::Failure => DeploymentState::Failure,
        }
    }

    #[must_use]
    pub const fn check_status(self) -> CheckRunStatus {
        match self {
            Self::InProgress => CheckRunStatus::InProgress,
            Self::Success | Self::Failure => CheckRunStatus::Completed,
        }
    }

    #[must_use]
    pub const fn check_conclusion(self) -> Option<CheckRunConclusion> {
        match self {
            Self::InProgress => None,
            Self::Success => Some(CheckRunConclusion::Success),
            Self::Failure => Some(CheckRunConclusion::Failure),
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::InProgress => "In progress",
            Self::Success => "Succeeded",
            Self::Failure => "Failed",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.deployment_state().as_str()
    }
}

impl fmt::Display for ActionableState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deployment switch phase recorded in `deploy_logs/<host>_<deployment_id>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DeployPhase {
    WaitingForPeers,
    Realising,
    Switching,
    Succeeded,
    FailedRealise,
    FailedSwitch,
    Custom(String),
}

impl DeployPhase {
    #[must_use]
    pub const fn as_str(&self) -> &str {
        match self {
            Self::WaitingForPeers => "waiting_for_peers",
            Self::Realising => "realising",
            Self::Switching => "switching",
            Self::Succeeded => "succeeded",
            Self::FailedRealise => "failed_realise",
            Self::FailedSwitch => "failed_switch",
            Self::Custom(other) => other.as_str(),
        }
    }
}

impl DeployPhase {
    const fn from_known(value: &str) -> Option<Self> {
        match value.as_bytes() {
            b"waiting_for_peers" => Some(Self::WaitingForPeers),
            b"realising" => Some(Self::Realising),
            b"switching" => Some(Self::Switching),
            b"succeeded" => Some(Self::Succeeded),
            b"failed_realise" => Some(Self::FailedRealise),
            b"failed_switch" => Some(Self::FailedSwitch),
            _ => None,
        }
    }
}

impl From<&str> for DeployPhase {
    fn from(value: &str) -> Self {
        Self::from_known(value).unwrap_or_else(|| Self::Custom(value.to_owned()))
    }
}

impl From<String> for DeployPhase {
    fn from(value: String) -> Self {
        Self::from_known(&value).unwrap_or(Self::Custom(value))
    }
}

impl fmt::Display for DeployPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for DeployPhase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DeployPhase {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// Deserialize an optional string, treating `""` as `None` (while serializing `None` as `null`).
///
/// # Errors
/// Returns a deserialization error when the input is neither a string nor `null`.
pub fn deserialize_non_empty<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.filter(|s| !s.is_empty()))
}

/// Deserialize an optional [`DeployPhase`], treating `""` as `None`.
///
/// # Errors
/// Returns a deserialization error when the input is neither a string nor `null`.
pub fn deserialize_opt_phase<'de, D>(deserializer: D) -> Result<Option<DeployPhase>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .filter(|s| !s.is_empty())
        .map(DeployPhase::from))
}

/// Deployment metadata stored in `deploy_meta/dep_<id>` and `deploy_meta/host_<host>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployMeta {
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub host: Option<String>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub rev: Option<String>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub store_path: Option<String>,
    pub build_id: Option<u64>,
    pub req_build_id: Option<u64>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub runlog_uuid: Option<String>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub log_url: Option<String>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub environment_url: Option<String>,
    pub deployment_id: Option<u64>,
    pub active_deployment_id: Option<u64>,
    pub check_run_id: Option<u64>,
    pub check_run_completed: bool,
    #[serde(deserialize_with = "deserialize_non_empty")]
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
}

/// Compact in-memory fingerprint of a [`DeployLog`] for deduplicating status updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFingerprint {
    pub diff_len: usize,
    pub finished_at: Option<i64>,
    pub log_len: usize,
    pub phase: Option<DeployPhase>,
    pub started_at: Option<i64>,
}

/// Deploy switch log entry stored in `deploy_logs/<host>_<deployment_id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeployLog {
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub host: Option<String>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub store_path: Option<String>,
    #[serde(deserialize_with = "deserialize_non_empty")]
    pub previous_path: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_phase")]
    pub phase: Option<DeployPhase>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    // Keep `None` (unavailable) distinct from `Some("")` (no package changes).
    pub diff: Option<String>,
    pub log: Option<String>,
}

impl DeployLog {
    /// Compute elapsed duration in seconds when both bounds are present and ordered.
    #[must_use]
    pub fn duration_seconds(&self) -> Option<u64> {
        let (started, finished) = (self.started_at?, self.finished_at?);
        (finished >= started).then(|| finished.abs_diff(started))
    }

    /// Build a lightweight fingerprint for in-memory deduplication.
    #[must_use]
    pub fn fingerprint(&self) -> LogFingerprint {
        LogFingerprint {
            diff_len: self.diff.as_deref().map_or(0, str::len),
            finished_at: self.finished_at,
            log_len: self.log.as_deref().map_or(0, str::len),
            phase: self.phase.clone(),
            started_at: self.started_at,
        }
    }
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

/// Deserialize an optional `u64` from a non-negative integer or ASCII-digit string without allocating a DOM.
///
/// Invalid types (such as booleans, floats, arrays, objects, or non-digit strings) deserialize to `None`.
///
/// # Errors
/// Returns a deserialization error only when the underlying stream is malformed.
pub fn deserialize_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptU64Visitor;

    impl<'de> serde::de::Visitor<'de> for OptU64Visitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional non-negative integer or digit string")
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(u64::try_from(v).ok())
        }

        fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(parse_digits(v))
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    deserializer.deserialize_any(OptU64Visitor)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Deserialize)]
    struct IdDto {
        #[serde(default, deserialize_with = "deserialize_opt_u64")]
        id: Option<u64>,
    }

    #[test]
    fn opt_u64_parsing_matches_contract() {
        for (raw, expected) in [
            (json!({"id": 123}), Some(123)),
            (json!({"id": "456"}), Some(456)),
            (json!({"id": null}), None),
            (json!({}), None),
            (json!({"id": true}), None),
            (json!({"id": false}), None),
            (json!({"id": "abc"}), None),
            (json!({"id": "+123"}), None),
            (json!({"id": -1}), None),
            (json!({"id": 1.5}), None),
            (json!({"id": [1, 2]}), None),
            (json!({"id": {"a": 1}}), None),
        ] {
            let parsed: IdDto = serde_json::from_value(raw.clone()).expect("deserialize IdDto");
            assert_eq!(parsed.id, expected, "input: {raw}");
        }
    }

    #[test]
    fn non_empty_metadata_preserves_diff_empty_string() {
        let meta: DeployMeta = serde_json::from_value(json!({
            "host": "",
            "log_url": "",
            "environment_url": "https://hydra.ts.rasor.us/build/1",
        }))
        .expect("deserialize meta");
        assert_eq!(meta.host, None);
        assert_eq!(meta.log_url, None);
        assert_eq!(
            meta.environment_url.as_deref(),
            Some("https://hydra.ts.rasor.us/build/1")
        );
        let serialized = serde_json::to_value(&meta).expect("serialize meta");
        assert_eq!(serialized["host"], json!(null));

        let log_empty: DeployLog =
            serde_json::from_value(json!({"host": "", "phase": "", "diff": ""}))
                .expect("deserialize empty diff");
        assert_eq!(log_empty.host, None);
        assert_eq!(log_empty.phase, None);
        assert_eq!(log_empty.diff.as_deref(), Some(""));

        let log_missing: DeployLog =
            serde_json::from_value(json!({"phase": "switching"})).expect("deserialize missing");
        assert_eq!(log_missing.phase, Some(DeployPhase::Switching));
        assert_eq!(log_missing.diff, None);
    }

    #[test]
    fn deploy_log_duration_and_fingerprint() {
        let log = DeployLog {
            phase: Some(DeployPhase::Succeeded),
            started_at: Some(1000),
            finished_at: Some(1017),
            diff: Some("abc".to_owned()),
            log: Some("hello".to_owned()),
            ..Default::default()
        };
        assert_eq!(log.duration_seconds(), Some(17));
        let mut modified = log.clone();
        modified.log = Some("hello!".to_owned());
        assert_ne!(log.fingerprint(), modified.fingerprint());

        let reversed = DeployLog {
            started_at: Some(200),
            finished_at: Some(100),
            ..Default::default()
        };
        assert_eq!(reversed.duration_seconds(), None);
    }
}
