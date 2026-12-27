//! Configuration loaded from environment variables.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Errors produced when loading or validating [`MonitorConfig`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("HA_BASE_URL environment variable is required")]
    MissingHaBaseUrl,
    #[error("Unsupported HA_BASE_URL scheme: '{0}'")]
    UnsupportedScheme(String),
    #[error("Invalid float for {key}: '{value}'")]
    InvalidFloat { key: &'static str, value: String },
    #[error("Invalid integer for {key}: '{value}'")]
    InvalidInt { key: &'static str, value: String },
}

/// Runtime configuration for `ha-monitor`.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorConfig {
    pub ha_base_url: String,
    pub llama_url: String,
    pub monitor_dir: PathBuf,
    pub ha_token_file: PathBuf,
    pub notify_webhook_url_file: PathBuf,
    pub global_mcp_config_file: PathBuf,
    pub tier2_model: String,
    pub audit_model: String,
    pub curator_model: String,
    pub agy_bin: String,
    pub episode_quiet_seconds: f64,
    pub episode_max_seconds: f64,
    pub urgent_flush_seconds: f64,
    pub watchdog_interval_seconds: f64,
    pub alert_cooldown_seconds: f64,
    pub tier2_benign_cooldown_seconds: f64,
    pub tier2_clearance_ttl_seconds: f64,
    pub tier1_timeout_seconds: f64,
    pub tier2_timeout_seconds: f64,
    pub audit_timeout_seconds: f64,
    pub journal_max_bytes: u64,
    pub journal_max_rows: usize,
    pub max_saved_transcripts: usize,
}

impl MonitorConfig {
    /// Construct a configuration with standard defaults derived from `monitor_dir`.
    #[must_use]
    pub fn with_defaults(ha_base_url: impl Into<String>, monitor_dir: impl Into<PathBuf>) -> Self {
        let dir = monitor_dir.into();
        let ha_token_file = dir.join("secrets").join("ha-token");
        let notify_webhook_url_file = dir.join("secrets").join("notify-webhook-url");
        let global_mcp_config_file = PathBuf::from(".gemini/config/mcp_config.json");
        Self {
            ha_base_url: ha_base_url.into(),
            llama_url: "http://172.30.0.1:11435".to_owned(),
            monitor_dir: dir,
            ha_token_file,
            notify_webhook_url_file,
            global_mcp_config_file,
            tier2_model: "gemini-4-neon-medium".to_owned(),
            audit_model: "gemini-4-neon-high".to_owned(),
            curator_model: "gemini-4-neon-low".to_owned(),
            agy_bin: "agy".to_owned(),
            episode_quiet_seconds: 15.0,
            episode_max_seconds: 45.0,
            urgent_flush_seconds: 3.0,
            watchdog_interval_seconds: 300.0,
            alert_cooldown_seconds: 21_600.0,
            tier2_benign_cooldown_seconds: 7_200.0,
            tier2_clearance_ttl_seconds: 21_600.0,
            tier1_timeout_seconds: 60.0,
            tier2_timeout_seconds: 180.0,
            audit_timeout_seconds: 600.0,
            journal_max_bytes: 5 * 1024 * 1024,
            journal_max_rows: 10_000,
            max_saved_transcripts: 100,
        }
    }

    /// Load configuration from the current process environment.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `HA_BASE_URL` is missing/empty or a numeric variable cannot parse.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_env_lookup(|key| std::env::var(key).ok())
    }

    /// Load configuration from an explicit map without mutating process environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `HA_BASE_URL` is missing/empty or a numeric variable cannot parse.
    pub fn from_env_map<S: std::hash::BuildHasher>(
        env: &HashMap<String, String, S>,
    ) -> Result<Self, ConfigError> {
        Self::from_env_lookup(|key| env.get(key).cloned())
    }

    /// Load configuration using an arbitrary lookup closure.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `HA_BASE_URL` is missing/empty or a numeric variable cannot parse.
    pub fn from_env_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let monitor_dir = PathBuf::from(
            get("HA_MONITOR_DIR")
                .unwrap_or_else(|| "/var/lib/antigravity/home/ha-monitor".to_owned()),
        );
        let ha_base_url = get("HA_BASE_URL").unwrap_or_default().trim().to_owned();
        if ha_base_url.is_empty() {
            return Err(ConfigError::MissingHaBaseUrl);
        }
        let llama_url = get("LLAMA_URL")
            .unwrap_or_else(|| "http://172.30.0.1:11435".to_owned())
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let home_dir = get("HOME")
            .filter(|h| !h.is_empty())
            .map_or_else(|| PathBuf::from("."), PathBuf::from);

        let invalid_float = |key, value| ConfigError::InvalidFloat { key, value };
        let invalid_int = |key, value| ConfigError::InvalidInt { key, value };
        let env_or = |key, default: &str| get(key).unwrap_or_else(|| default.to_owned());
        let path_or = |key, default: PathBuf| get(key).map_or(default, PathBuf::from);

        Ok(Self {
            ha_base_url: ha_base_url.trim_end_matches('/').to_owned(),
            llama_url,
            ha_token_file: path_or("HA_TOKEN_FILE", monitor_dir.join("secrets/ha-token")),
            notify_webhook_url_file: path_or(
                "NOTIFY_WEBHOOK_URL_FILE",
                monitor_dir.join("secrets/notify-webhook-url"),
            ),
            global_mcp_config_file: path_or(
                "GLOBAL_MCP_CONFIG_FILE",
                home_dir.join(".gemini/config/mcp_config.json"),
            ),
            monitor_dir,
            tier2_model: env_or("TIER2_MODEL", "gemini-4-neon-medium"),
            audit_model: env_or("AUDIT_MODEL", "gemini-4-neon-high"),
            curator_model: env_or("CURATOR_MODEL", "gemini-4-neon-low"),
            agy_bin: env_or("AGY_BIN", "agy"),
            episode_quiet_seconds: parse_env(&get, "EPISODE_QUIET_SECONDS", 15.0, invalid_float)?,
            episode_max_seconds: parse_env(&get, "EPISODE_MAX_SECONDS", 45.0, invalid_float)?,
            urgent_flush_seconds: parse_env(&get, "URGENT_FLUSH_SECONDS", 3.0, invalid_float)?,
            watchdog_interval_seconds: parse_env(
                &get,
                "WATCHDOG_INTERVAL_SECONDS",
                300.0,
                invalid_float,
            )?,
            alert_cooldown_seconds: parse_env(
                &get,
                "ALERT_COOLDOWN_SECONDS",
                21_600.0,
                invalid_float,
            )?,
            tier2_benign_cooldown_seconds: parse_env(
                &get,
                "TIER2_BENIGN_COOLDOWN_SECONDS",
                7_200.0,
                invalid_float,
            )?,
            tier2_clearance_ttl_seconds: parse_env(
                &get,
                "TIER2_CLEARANCE_TTL_SECONDS",
                21_600.0,
                invalid_float,
            )?,
            tier1_timeout_seconds: parse_env(&get, "TIER1_TIMEOUT_SECONDS", 60.0, invalid_float)?,
            tier2_timeout_seconds: parse_env(&get, "TIER2_TIMEOUT_SECONDS", 180.0, invalid_float)?,
            audit_timeout_seconds: parse_env(&get, "AUDIT_TIMEOUT_SECONDS", 600.0, invalid_float)?,
            journal_max_bytes: parse_env(&get, "JOURNAL_MAX_BYTES", 5 * 1024 * 1024, invalid_int)?,
            journal_max_rows: parse_env(&get, "JOURNAL_MAX_ROWS", 10_000, invalid_int)?,
            max_saved_transcripts: parse_env(&get, "MAX_SAVED_TRANSCRIPTS", 100, invalid_int)?,
        })
    }

    #[must_use]
    pub fn workspace_dir(&self) -> PathBuf {
        self.monitor_dir.join("workspace")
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
    pub fn transcripts_dir(&self) -> PathBuf {
        self.data_dir().join("transcripts")
    }

    /// Derive the Home Assistant WebSocket endpoint from `ha_base_url`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::UnsupportedScheme`] if `ha_base_url` does not start with
    /// `https://` or `http://`.
    pub fn ha_websocket_url(&self) -> Result<String, ConfigError> {
        let base = self.ha_base_url.trim_end_matches('/');
        if let Some(rest) = base.strip_prefix("https://") {
            return Ok(format!("wss://{rest}/api/websocket"));
        }
        if let Some(rest) = base.strip_prefix("http://") {
            return Ok(format!("ws://{rest}/api/websocket"));
        }
        Err(ConfigError::UnsupportedScheme(self.ha_base_url.clone()))
    }

    /// Helper returning the configured monitor directory path.
    #[must_use]
    pub fn monitor_dir(&self) -> &Path {
        &self.monitor_dir
    }
}

fn parse_env<T: std::str::FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    key: &'static str,
    default: T,
    make_err: fn(&'static str, String) -> ConfigError,
) -> Result<T, ConfigError> {
    get(key).map_or(Ok(default), |raw| {
        raw.trim().parse().map_err(|_| make_err(key, raw))
    })
}
