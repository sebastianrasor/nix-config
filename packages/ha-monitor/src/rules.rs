//! Externalized, hot-reloadable telemetry filter, watchdog, and household rules.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::filter::IGNORED_SUBSTRINGS;
use crate::watchdog::SKIP_FLATLINE_SUBSTRINGS;

pub(crate) const DEFAULT_NON_SECURITY_COVER_SUFFIXES: &[&str] = &["_desk"];
pub(crate) const DEFAULT_PHASE_VOLTAGE_PREFIX: &str = "sensor.garage_power_monitor_phase_";
/// Upper bound on numeric rule thresholds to reject extreme finite floats like `1e300`.
const MAX_RULE_VALUE: f64 = 1e9;

/// Errors produced when loading or validating [`MonitorRules`].
#[derive(Debug, thiserror::Error)]
pub enum RulesError {
    #[error("I/O error reading rules file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid JSON in rules file: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invalid rule value for {field}: {reason}")]
    InvalidValue { field: &'static str, reason: String },
}

fn owned_strings(slice: &[&str]) -> Vec<String> {
    slice.iter().map(|s| (*s).to_owned()).collect()
}

/// Configurable telemetry compression deadbands and entity classification rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilterRules {
    pub temp_deadband: f64,
    pub humidity_deadband: f64,
    pub power_deadband: f64,
    pub branch_power_deadband: f64,
    pub main_power_deadband: f64,
    pub voltage_deadband: f64,
    pub outlet_active_watts: f64,
    pub main_active_watts: f64,
    pub ignored_substrings: Vec<String>,
    pub phase_voltage_prefix: String,
    pub total_power_entity: String,
    pub main_power_entities: Vec<String>,
    pub branch_power_prefix: String,
    pub non_security_cover_suffixes: Vec<String>,
    pub non_urgent_fault_domains: Vec<String>,
}

impl Default for FilterRules {
    fn default() -> Self {
        Self {
            temp_deadband: 2.0,
            humidity_deadband: 5.0,
            power_deadband: 75.0,
            branch_power_deadband: 150.0,
            main_power_deadband: 500.0,
            voltage_deadband: 3.0,
            outlet_active_watts: 15.0,
            main_active_watts: 200.0,
            ignored_substrings: owned_strings(IGNORED_SUBSTRINGS),
            phase_voltage_prefix: DEFAULT_PHASE_VOLTAGE_PREFIX.to_owned(),
            total_power_entity: "sensor.garage_power_monitor_total_power".to_owned(),
            main_power_entities: owned_strings(&[
                "sensor.garage_power_monitor_total_power",
                "sensor.garage_power_monitor_phase_a_power",
                "sensor.garage_power_monitor_phase_b_power",
            ]),
            branch_power_prefix: "sensor.garage_power_monitor_ct_clamp_".to_owned(),
            non_security_cover_suffixes: owned_strings(DEFAULT_NON_SECURITY_COVER_SUFFIXES),
            non_urgent_fault_domains: owned_strings(&["media_player"]),
        }
    }
}

/// Configurable synthetic watchdog dwell, flatline, and cooldown rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchdogRules {
    pub door_dwell_seconds: f64,
    pub window_hvac_dwell_seconds: f64,
    pub humidity_threshold: f64,
    pub humidity_dwell_seconds: f64,
    pub vacuum_error_dwell_seconds: f64,
    pub appliance_running_dwell_seconds: f64,
    pub flatline_seconds: f64,
    pub repeat_cooldown_seconds: f64,
    pub urgent_repeat_cooldown_seconds: f64,
    pub garage_cover_entities: Vec<String>,
    pub skip_flatline_substrings: Vec<String>,
}

impl Default for WatchdogRules {
    fn default() -> Self {
        Self {
            door_dwell_seconds: 600.0,
            window_hvac_dwell_seconds: 1_200.0,
            humidity_threshold: 70.0,
            humidity_dwell_seconds: 2_700.0,
            vacuum_error_dwell_seconds: 10_800.0,
            appliance_running_dwell_seconds: 14_400.0,
            flatline_seconds: 28_800.0,
            repeat_cooldown_seconds: 43_200.0,
            urgent_repeat_cooldown_seconds: 1_800.0,
            garage_cover_entities: owned_strings(&["cover.garage_door"]),
            skip_flatline_substrings: owned_strings(SKIP_FLATLINE_SUBSTRINGS),
        }
    }
}

/// Configurable `log_watch` persistence and repetition promotion rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchRules {
    pub persist_promote_seconds: f64,
    pub repeat_window_seconds: f64,
    pub repeat_promote_count: usize,
    pub active_context_ttl_seconds: f64,
    pub max_active_context: usize,
}

impl Default for WatchRules {
    fn default() -> Self {
        Self {
            persist_promote_seconds: 900.0,
            repeat_window_seconds: 3_600.0,
            repeat_promote_count: 3,
            active_context_ttl_seconds: 7_200.0,
            max_active_context: 5,
        }
    }
}

/// Configurable household identity entities used by `ShadowState` and feedback learning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HouseholdRules {
    pub sleep_state_entity: String,
    pub feedback_entity: String,
    pub non_security_cover_suffixes: Vec<String>,
}

impl Default for HouseholdRules {
    fn default() -> Self {
        Self {
            sleep_state_entity: "input_select.sleep_state".to_owned(),
            feedback_entity: "input_text.ha_monitor_feedback".to_owned(),
            non_security_cover_suffixes: owned_strings(DEFAULT_NON_SECURITY_COVER_SUFFIXES),
        }
    }
}

/// Top-level externalized rules schema (`monitor-rules.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MonitorRules {
    pub filter: FilterRules,
    pub watchdog: WatchdogRules,
    pub watch: WatchRules,
    pub household: HouseholdRules,
}

fn validate_positive(fields: &[(&'static str, f64)]) -> Result<(), RulesError> {
    for &(field, value) in fields {
        if !value.is_finite() || value <= 0.0 || value > MAX_RULE_VALUE {
            return Err(RulesError::InvalidValue {
                field,
                reason: format!("expected positive finite number <= {MAX_RULE_VALUE}, got {value}"),
            });
        }
    }
    Ok(())
}

fn validate_non_empty_strings(field: &'static str, items: &[String]) -> Result<(), RulesError> {
    if items.iter().any(|s| s.trim().is_empty()) {
        return Err(RulesError::InvalidValue {
            field,
            reason: "entries must not be empty or whitespace-only".to_owned(),
        });
    }
    Ok(())
}

impl FilterRules {
    /// Validate numeric invariants and substring lists on filter thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold is invalid or any pattern is empty.
    pub fn validate(&self) -> Result<(), RulesError> {
        validate_positive(&[
            ("filter.temp_deadband", self.temp_deadband),
            ("filter.humidity_deadband", self.humidity_deadband),
            ("filter.power_deadband", self.power_deadband),
            ("filter.branch_power_deadband", self.branch_power_deadband),
            ("filter.main_power_deadband", self.main_power_deadband),
            ("filter.voltage_deadband", self.voltage_deadband),
            ("filter.outlet_active_watts", self.outlet_active_watts),
            ("filter.main_active_watts", self.main_active_watts),
        ])?;
        validate_non_empty_strings("filter.ignored_substrings", &self.ignored_substrings)?;
        validate_non_empty_strings("filter.main_power_entities", &self.main_power_entities)?;
        validate_non_empty_strings(
            "filter.non_security_cover_suffixes",
            &self.non_security_cover_suffixes,
        )?;
        validate_non_empty_strings(
            "filter.non_urgent_fault_domains",
            &self.non_urgent_fault_domains,
        )?;
        Ok(())
    }
}

impl WatchdogRules {
    /// Validate numeric invariants and string lists on watchdog thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold is invalid or any pattern is empty.
    pub fn validate(&self) -> Result<(), RulesError> {
        validate_positive(&[
            ("watchdog.door_dwell_seconds", self.door_dwell_seconds),
            (
                "watchdog.window_hvac_dwell_seconds",
                self.window_hvac_dwell_seconds,
            ),
            ("watchdog.humidity_threshold", self.humidity_threshold),
            (
                "watchdog.humidity_dwell_seconds",
                self.humidity_dwell_seconds,
            ),
            (
                "watchdog.vacuum_error_dwell_seconds",
                self.vacuum_error_dwell_seconds,
            ),
            (
                "watchdog.appliance_running_dwell_seconds",
                self.appliance_running_dwell_seconds,
            ),
            ("watchdog.flatline_seconds", self.flatline_seconds),
            (
                "watchdog.repeat_cooldown_seconds",
                self.repeat_cooldown_seconds,
            ),
            (
                "watchdog.urgent_repeat_cooldown_seconds",
                self.urgent_repeat_cooldown_seconds,
            ),
        ])?;
        validate_non_empty_strings(
            "watchdog.garage_cover_entities",
            &self.garage_cover_entities,
        )?;
        validate_non_empty_strings(
            "watchdog.skip_flatline_substrings",
            &self.skip_flatline_substrings,
        )?;
        Ok(())
    }
}

impl WatchRules {
    /// Validate numeric invariants on `log_watch` promotion thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold or count is invalid.
    pub fn validate(&self) -> Result<(), RulesError> {
        validate_positive(&[
            (
                "watch.persist_promote_seconds",
                self.persist_promote_seconds,
            ),
            ("watch.repeat_window_seconds", self.repeat_window_seconds),
            (
                "watch.active_context_ttl_seconds",
                self.active_context_ttl_seconds,
            ),
        ])?;
        if self.repeat_promote_count < 2 {
            return Err(RulesError::InvalidValue {
                field: "watch.repeat_promote_count",
                reason: format!("expected >= 2, got {}", self.repeat_promote_count),
            });
        }
        if self.max_active_context == 0 {
            return Err(RulesError::InvalidValue {
                field: "watch.max_active_context",
                reason: "expected >= 1, got 0".to_owned(),
            });
        }
        Ok(())
    }
}

impl MonitorRules {
    /// Keep the duplicated `non_security_cover_suffixes` field consistent across filter and
    /// household rules while retaining backwards compatibility with existing JSON files.
    fn sync_cover_suffixes(&mut self) -> Result<(), RulesError> {
        let default = owned_strings(DEFAULT_NON_SECURITY_COVER_SUFFIXES);
        let filter_custom = self.filter.non_security_cover_suffixes != default;
        let household_custom = self.household.non_security_cover_suffixes != default;
        match (filter_custom, household_custom) {
            (true, false) => {
                self.household
                    .non_security_cover_suffixes
                    .clone_from(&self.filter.non_security_cover_suffixes);
            }
            (false, true) => {
                self.filter
                    .non_security_cover_suffixes
                    .clone_from(&self.household.non_security_cover_suffixes);
            }
            (true, true)
                if self.filter.non_security_cover_suffixes
                    != self.household.non_security_cover_suffixes =>
            {
                return Err(RulesError::InvalidValue {
                    field: "non_security_cover_suffixes",
                    reason: "filter.non_security_cover_suffixes and household.non_security_cover_suffixes differ".to_owned(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Parse and validate rules from JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError`] on JSON parse failure, unknown keys, or invalid rule values.
    pub fn from_json_str(raw: &str) -> Result<Self, RulesError> {
        let mut rules: Self = serde_json::from_str(raw)?;
        rules.sync_cover_suffixes()?;
        rules.validate()?;
        Ok(rules)
    }

    /// Load and validate rules from a JSON file on disk.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError`] if reading, parsing, or validation fails.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, RulesError> {
        let text = fs::read_to_string(path.as_ref())?;
        Self::from_json_str(&text)
    }

    /// Validate numeric invariants and pattern lists across all rule sections.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold or pattern list is invalid.
    pub fn validate(&self) -> Result<(), RulesError> {
        self.filter.validate()?;
        self.watchdog.validate()?;
        self.watch.validate()?;
        validate_non_empty_strings(
            "household.non_security_cover_suffixes",
            &self.household.non_security_cover_suffixes,
        )?;
        Ok(())
    }
}

/// Content-hash-based hot-reloader for `monitor-rules.json`.
#[derive(Debug, Clone)]
pub struct RulesLoader {
    path: PathBuf,
    last_hash: Option<[u8; 32]>,
    had_file: bool,
}

impl RulesLoader {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            last_hash: None,
            had_file: false,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn parse_bytes(&self, bytes: &[u8], msg: &str) -> Option<MonitorRules> {
        std::str::from_utf8(bytes)
            .map_err(|err| {
                RulesError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("rules file is not valid UTF-8: {err}"),
                ))
            })
            .and_then(MonitorRules::from_json_str)
            .inspect_err(|err| warn!(path = %self.path.display(), error = %err, "{msg}"))
            .ok()
    }

    /// Load rules at startup, falling back to built-in defaults if missing or invalid.
    pub fn load_initial(&mut self) -> MonitorRules {
        match fs::read(&self.path) {
            Ok(bytes) => {
                self.had_file = true;
                self.last_hash = Some(Sha256::digest(&bytes).into());
                self.parse_bytes(&bytes, "Failed to load rules; using built-in defaults")
                    .unwrap_or_default()
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.had_file = false;
                self.last_hash = None;
                MonitorRules::default()
            }
            Err(err) => {
                warn!(path = %self.path.display(), error = %err, "Failed to read rules; using built-in defaults");
                MonitorRules::default()
            }
        }
    }

    /// Reload rules if the backing file was created, modified, or deleted since the last check.
    pub fn reload_if_changed(&mut self) -> Option<MonitorRules> {
        let bytes = match fs::read(&self.path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if self.had_file {
                    warn!(path = %self.path.display(), "Rules file deleted; reverting to built-in defaults");
                    self.had_file = false;
                    self.last_hash = None;
                    return Some(MonitorRules::default());
                }
                return None;
            }
            Err(err) => {
                warn!(path = %self.path.display(), error = %err, "Failed to read rules file for reload");
                return None;
            }
        };
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        if self.had_file && self.last_hash.as_ref() == Some(&hash) {
            return None;
        }
        self.had_file = true;
        self.last_hash = Some(hash);
        self.parse_bytes(&bytes, "Ignoring invalid rules update")
    }
}
