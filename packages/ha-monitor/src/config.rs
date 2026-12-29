//! Configuration loaded from environment variables.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use url::Url;

pub const DEFAULT_MONITOR_DIR: &str = "/var/lib/antigravity/home/ha-monitor";
const DEFAULT_LLAMA_URL: &str = "http://172.30.0.1:11435";
/// Maximum allowed config duration (100 years), keeping `chrono::DateTime<Utc>` arithmetic overflow-free.
const MAX_CONFIG_DURATION_SECS: f64 = 100.0 * 365.0 * 86_400.0;

const KNOWN_ENV_KEYS: &[&str] = &[
    "HA_BASE_URL",
    "LLAMA_URL",
    "HA_MONITOR_DIR",
    "FOLLOWUP_WORKSPACE_DIR",
    "HOME",
    "HA_TOKEN_FILE",
    "NOTIFY_WEBHOOK_URL_FILE",
    "GLOBAL_MCP_CONFIG_FILE",
    "TIER2_MODEL",
    "AUDIT_MODEL",
    "CURATOR_MODEL",
    "AGY_BIN",
    "AGY_PROJECT",
    "EPISODE_QUIET_SECONDS",
    "EPISODE_MAX_SECONDS",
    "URGENT_FLUSH_SECONDS",
    "WATCHDOG_INTERVAL_SECONDS",
    "ALERT_COOLDOWN_SECONDS",
    "TIER2_BENIGN_COOLDOWN_SECONDS",
    "TIER2_CLEARANCE_TTL_SECONDS",
    "TIER1_TIMEOUT_SECONDS",
    "TIER2_TIMEOUT_SECONDS",
    "AUDIT_TIMEOUT_SECONDS",
    "JOURNAL_MAX_ROWS",
    "MAX_SAVED_TRANSCRIPTS",
];

/// Errors produced when loading or validating [`MonitorConfig`].
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("HA_BASE_URL environment variable is required")]
    MissingHaBaseUrl,
    #[error("Invalid URL for {key}: {source}")]
    InvalidUrl {
        key: &'static str,
        #[source]
        source: url::ParseError,
    },
    #[error("Unsupported URL scheme: '{0}'")]
    UnsupportedScheme(String),
    #[error("Invalid duration seconds for {key}: {value}")]
    InvalidDuration { key: &'static str, value: f64 },
    #[error("Invalid count for {key}: {value} (must be >= 1)")]
    InvalidCount { key: &'static str, value: usize },
    #[error("EPISODE_QUIET_SECONDS ({quiet:?}) must not exceed EPISODE_MAX_SECONDS ({max:?})")]
    InvalidDurationOrder { quiet: Duration, max: Duration },
    #[error("Environment variable {key} contains non-UTF-8 data")]
    NonUtf8Env { key: String },
    #[error("Environment parsing error: {0}")]
    Env(#[from] envy::Error),
}

#[derive(Debug, Default, Deserialize)]
struct RawEnvConfig {
    ha_base_url: Option<String>,
    llama_url: Option<String>,
    ha_monitor_dir: Option<PathBuf>,
    followup_workspace_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    ha_token_file: Option<PathBuf>,
    notify_webhook_url_file: Option<PathBuf>,
    global_mcp_config_file: Option<PathBuf>,
    tier2_model: Option<String>,
    audit_model: Option<String>,
    curator_model: Option<String>,
    agy_bin: Option<PathBuf>,
    agy_project: Option<String>,
    episode_quiet_seconds: Option<f64>,
    episode_max_seconds: Option<f64>,
    urgent_flush_seconds: Option<f64>,
    watchdog_interval_seconds: Option<f64>,
    alert_cooldown_seconds: Option<f64>,
    tier2_benign_cooldown_seconds: Option<f64>,
    tier2_clearance_ttl_seconds: Option<f64>,
    tier1_timeout_seconds: Option<f64>,
    tier2_timeout_seconds: Option<f64>,
    audit_timeout_seconds: Option<f64>,
    journal_max_rows: Option<usize>,
    max_saved_transcripts: Option<usize>,
}

/// Runtime configuration for `ha-monitor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorConfig {
    pub ha_base_url: Url,
    pub llama_url: Url,
    pub monitor_dir: PathBuf,
    pub followup_workspace_dir: PathBuf,
    pub ha_token_file: PathBuf,
    pub notify_webhook_url_file: PathBuf,
    pub global_mcp_config_file: PathBuf,
    pub tier2_model: String,
    pub audit_model: String,
    pub curator_model: String,
    pub agy_bin: PathBuf,
    pub agy_project: Option<String>,
    pub episode_quiet: Duration,
    pub episode_max: Duration,
    pub urgent_flush: Duration,
    pub watchdog_interval: Duration,
    pub alert_cooldown: Duration,
    pub tier2_benign_cooldown: Duration,
    pub tier2_clearance_ttl: Duration,
    pub tier1_timeout: Duration,
    pub tier2_timeout: Duration,
    pub audit_timeout: Duration,
    pub journal_max_rows: usize,
    pub max_saved_transcripts: usize,
}

fn parse_http_url(key: &'static str, raw: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(raw).map_err(|source| ConfigError::InvalidUrl { key, source })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::UnsupportedScheme(url.scheme().to_owned()));
    }
    Ok(url)
}

fn parse_positive_duration(
    key: &'static str,
    raw: Option<f64>,
    default: Duration,
) -> Result<Duration, ConfigError> {
    let Some(value) = raw else {
        return Ok(default);
    };
    if !value.is_finite() || value <= 0.0 || value > MAX_CONFIG_DURATION_SECS {
        return Err(ConfigError::InvalidDuration { key, value });
    }
    Duration::try_from_secs_f64(value).map_err(|_| ConfigError::InvalidDuration { key, value })
}

const fn validate_positive_count(key: &'static str, value: usize) -> Result<usize, ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidCount { key, value });
    }
    Ok(value)
}

fn apply_duration_overrides(
    cfg: &mut MonitorConfig,
    raw: &RawEnvConfig,
) -> Result<(), ConfigError> {
    for (key, value, slot) in [
        (
            "EPISODE_QUIET_SECONDS",
            raw.episode_quiet_seconds,
            &mut cfg.episode_quiet,
        ),
        (
            "EPISODE_MAX_SECONDS",
            raw.episode_max_seconds,
            &mut cfg.episode_max,
        ),
        (
            "URGENT_FLUSH_SECONDS",
            raw.urgent_flush_seconds,
            &mut cfg.urgent_flush,
        ),
        (
            "WATCHDOG_INTERVAL_SECONDS",
            raw.watchdog_interval_seconds,
            &mut cfg.watchdog_interval,
        ),
        (
            "ALERT_COOLDOWN_SECONDS",
            raw.alert_cooldown_seconds,
            &mut cfg.alert_cooldown,
        ),
        (
            "TIER2_BENIGN_COOLDOWN_SECONDS",
            raw.tier2_benign_cooldown_seconds,
            &mut cfg.tier2_benign_cooldown,
        ),
        (
            "TIER2_CLEARANCE_TTL_SECONDS",
            raw.tier2_clearance_ttl_seconds,
            &mut cfg.tier2_clearance_ttl,
        ),
        (
            "TIER1_TIMEOUT_SECONDS",
            raw.tier1_timeout_seconds,
            &mut cfg.tier1_timeout,
        ),
        (
            "TIER2_TIMEOUT_SECONDS",
            raw.tier2_timeout_seconds,
            &mut cfg.tier2_timeout,
        ),
        (
            "AUDIT_TIMEOUT_SECONDS",
            raw.audit_timeout_seconds,
            &mut cfg.audit_timeout,
        ),
    ] {
        *slot = parse_positive_duration(key, value, *slot)?;
    }
    if cfg.episode_quiet > cfg.episode_max {
        return Err(ConfigError::InvalidDurationOrder {
            quiet: cfg.episode_quiet,
            max: cfg.episode_max,
        });
    }
    Ok(())
}

impl MonitorConfig {
    /// Construct a configuration with standard defaults derived from `monitor_dir`.
    ///
    /// # Panics
    ///
    /// Panics only if the compiled-in default `LLAMA_URL` constant is malformed.
    #[must_use]
    pub fn with_defaults(ha_base_url: Url, monitor_dir: impl Into<PathBuf>) -> Self {
        let dir = monitor_dir.into();
        let secrets = dir.join("secrets");
        Self {
            ha_base_url,
            llama_url: Url::parse(DEFAULT_LLAMA_URL).expect("valid default LLAMA_URL"),
            ha_token_file: secrets.join("ha-token"),
            notify_webhook_url_file: secrets.join("notify-webhook-url"),
            global_mcp_config_file: PathBuf::new(),
            monitor_dir: dir,
            followup_workspace_dir: PathBuf::new(),
            tier2_model: "gemini-4-neon-medium".to_owned(),
            audit_model: "gemini-4-neon-high".to_owned(),
            curator_model: "gemini-4-neon-low".to_owned(),
            agy_bin: PathBuf::from("agy"),
            agy_project: None,
            episode_quiet: Duration::from_secs(15),
            episode_max: Duration::from_secs(45),
            urgent_flush: Duration::from_secs(3),
            watchdog_interval: Duration::from_secs(300),
            alert_cooldown: Duration::from_secs(21_600),
            tier2_benign_cooldown: Duration::from_secs(7_200),
            tier2_clearance_ttl: Duration::from_secs(21_600),
            tier1_timeout: Duration::from_secs(60),
            tier2_timeout: Duration::from_secs(180),
            audit_timeout: Duration::from_secs(600),
            journal_max_rows: 10_000,
            max_saved_transcripts: 100,
        }
    }

    /// Load configuration from the current process environment.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `HA_BASE_URL` is missing/invalid or any variable fails parsing.
    pub fn from_env() -> Result<Self, ConfigError> {
        let mut vars = Vec::new();
        for (raw_key, raw_val) in std::env::vars_os() {
            let Ok(key) = raw_key.into_string() else {
                continue;
            };
            match raw_val.into_string() {
                Ok(val) => vars.push((key, val)),
                Err(_) if KNOWN_ENV_KEYS.contains(&key.as_str()) => {
                    return Err(ConfigError::NonUtf8Env { key });
                }
                Err(_) => {}
            }
        }
        Self::from_env_iter(vars)
    }

    /// Load configuration from an explicit map without mutating process environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `HA_BASE_URL` is missing/invalid or any variable fails parsing.
    pub fn from_env_map<S: BuildHasher>(
        env: &HashMap<String, String, S>,
    ) -> Result<Self, ConfigError> {
        Self::from_env_iter(env.iter().map(|(k, v)| (k.clone(), v.clone())))
    }

    /// Load configuration from an iterator of `(key, value)` environment pairs.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `HA_BASE_URL` is missing/invalid or any variable fails parsing.
    pub fn from_env_iter(
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, ConfigError> {
        let non_empty = vars
            .into_iter()
            .map(|(k, v)| (k, v.trim().to_owned()))
            .filter(|(_, v)| !v.is_empty());
        let mut raw: RawEnvConfig = envy::from_iter(non_empty)?;

        let ha_raw = raw
            .ha_base_url
            .take()
            .ok_or(ConfigError::MissingHaBaseUrl)?;
        let monitor_dir = raw
            .ha_monitor_dir
            .take()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_MONITOR_DIR));
        let mut cfg = Self::with_defaults(parse_http_url("HA_BASE_URL", &ha_raw)?, monitor_dir);
        apply_duration_overrides(&mut cfg, &raw)?;

        if let Some(llama_raw) = raw.llama_url {
            cfg.llama_url = parse_http_url("LLAMA_URL", &llama_raw)?;
        }
        cfg.global_mcp_config_file = raw.global_mcp_config_file.unwrap_or_else(|| {
            raw.home.as_ref().map_or_else(PathBuf::new, |home| {
                home.join(".gemini/config/mcp_config.json")
            })
        });
        cfg.followup_workspace_dir = raw.followup_workspace_dir.unwrap_or_else(|| {
            raw.home
                .as_ref()
                .map_or_else(PathBuf::new, |home| home.join("workspace"))
        });
        cfg.ha_token_file = raw.ha_token_file.unwrap_or(cfg.ha_token_file);
        cfg.notify_webhook_url_file = raw
            .notify_webhook_url_file
            .unwrap_or(cfg.notify_webhook_url_file);
        cfg.tier2_model = raw.tier2_model.unwrap_or(cfg.tier2_model);
        cfg.audit_model = raw.audit_model.unwrap_or(cfg.audit_model);
        cfg.curator_model = raw.curator_model.unwrap_or(cfg.curator_model);
        cfg.agy_bin = raw.agy_bin.unwrap_or(cfg.agy_bin);
        cfg.agy_project = raw.agy_project;
        cfg.journal_max_rows = validate_positive_count(
            "JOURNAL_MAX_ROWS",
            raw.journal_max_rows.unwrap_or(cfg.journal_max_rows),
        )?;
        cfg.max_saved_transcripts = validate_positive_count(
            "MAX_SAVED_TRANSCRIPTS",
            raw.max_saved_transcripts
                .unwrap_or(cfg.max_saved_transcripts),
        )?;
        Ok(cfg)
    }

    #[must_use]
    pub fn workspace_dir(&self) -> PathBuf {
        self.monitor_dir.join("workspace")
    }
    #[must_use]
    pub fn followup_workspace_dir(&self) -> PathBuf {
        if self.followup_workspace_dir.as_os_str().is_empty() {
            self.workspace_dir()
        } else {
            self.followup_workspace_dir.clone()
        }
    }
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.monitor_dir.join("data")
    }
    #[must_use]
    pub fn baseline_file(&self) -> PathBuf {
        self.workspace_dir().join("home-baseline.md")
    }
    #[must_use]
    pub fn monitor_settings_file(&self) -> PathBuf {
        self.workspace_dir().join("monitor-settings.json")
    }
    #[must_use]
    pub fn rules_file(&self) -> PathBuf {
        self.workspace_dir().join("monitor-rules.json")
    }
    #[must_use]
    pub fn verdict_schema_file(&self) -> PathBuf {
        self.workspace_dir().join("verdict-schema.json")
    }
    #[must_use]
    pub fn workspace_mcp_config_file(&self) -> PathBuf {
        self.workspace_dir().join(".agents").join("mcp_config.json")
    }
    #[must_use]
    pub fn db_file(&self) -> PathBuf {
        self.data_dir().join("ha-monitor.db")
    }
    #[must_use]
    pub fn status_socket_file(&self) -> PathBuf {
        self.data_dir().join("ha-monitor.sock")
    }
    #[must_use]
    pub fn state_file(&self) -> PathBuf {
        self.data_dir().join("state.json")
    }
    #[must_use]
    pub fn journal_file(&self) -> PathBuf {
        self.data_dir().join("journal.jsonl")
    }
    #[must_use]
    pub fn suggested_notes_file(&self) -> PathBuf {
        self.data_dir().join("suggested-baseline-notes.md")
    }
    #[must_use]
    pub fn curator_conversation_id_file(&self) -> PathBuf {
        self.data_dir().join("curator-conversation-id")
    }
    #[must_use]
    pub fn audit_followup_conversation_id_file(&self) -> PathBuf {
        self.data_dir().join("audit-followup-conversation-id")
    }
    #[must_use]
    pub fn transcripts_dir(&self) -> PathBuf {
        self.data_dir().join("transcripts")
    }

    /// Derive the Home Assistant WebSocket endpoint from `ha_base_url`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::UnsupportedScheme`] if `ha_base_url` is not `http` or `https`.
    pub fn ha_websocket_url(&self) -> Result<Url, ConfigError> {
        let ws_scheme = match self.ha_base_url.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => return Err(ConfigError::UnsupportedScheme(other.to_owned())),
        };
        let mut ws = crate::append_url_path(&self.ha_base_url, "/api/websocket");
        ws.set_scheme(ws_scheme)
            .map_err(|()| ConfigError::UnsupportedScheme(ws_scheme.to_owned()))?;
        Ok(ws)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_extreme_duration_seconds() {
        let env = HashMap::from([
            ("HA_BASE_URL".to_owned(), "http://127.0.0.1:8123".to_owned()),
            ("ALERT_COOLDOWN_SECONDS".to_owned(), "1e20".to_owned()),
        ]);
        let err = MonitorConfig::from_env_map(&env).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidDuration {
                key: "ALERT_COOLDOWN_SECONDS",
                ..
            }
        ));
    }
}
