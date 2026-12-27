//! Externalized, hot-reloadable telemetry filter, watchdog, and household rules.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::filter::IGNORED_SUBSTRINGS;
use crate::watchdog::SKIP_FLATLINE_SUBSTRINGS;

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
            phase_voltage_prefix: "sensor.garage_power_monitor_phase_".to_owned(),
            total_power_entity: "sensor.garage_power_monitor_total_power".to_owned(),
            main_power_entities: owned_strings(&[
                "sensor.garage_power_monitor_total_power",
                "sensor.garage_power_monitor_phase_a_power",
                "sensor.garage_power_monitor_phase_b_power",
            ]),
            branch_power_prefix: "sensor.garage_power_monitor_ct_clamp_".to_owned(),
            non_security_cover_suffixes: owned_strings(&["_desk"]),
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
            garage_cover_entities: owned_strings(&["cover.garage_door"]),
            skip_flatline_substrings: owned_strings(SKIP_FLATLINE_SUBSTRINGS),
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
            non_security_cover_suffixes: owned_strings(&["_desk"]),
        }
    }
}

/// Top-level externalized rules schema (`monitor-rules.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MonitorRules {
    pub filter: FilterRules,
    pub watchdog: WatchdogRules,
    pub household: HouseholdRules,
}

fn validate_positive(fields: &[(&'static str, f64)]) -> Result<(), RulesError> {
    for &(field, value) in fields {
        if !value.is_finite() || value <= 0.0 {
            return Err(RulesError::InvalidValue {
                field,
                reason: format!("expected positive finite number, got {value}"),
            });
        }
    }
    Ok(())
}

impl FilterRules {
    /// Validate numeric invariants on filter thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold is non-finite or non-positive.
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
        ])
    }
}

impl WatchdogRules {
    /// Validate numeric invariants on watchdog thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold is non-finite or non-positive.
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
        ])
    }
}

impl MonitorRules {
    /// Parse and validate rules from JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError`] on JSON parse failure, unknown keys, or invalid numeric thresholds.
    pub fn from_json_str(raw: &str) -> Result<Self, RulesError> {
        let rules: Self = serde_json::from_str(raw)?;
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

    /// Validate numeric invariants on all rule thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold is non-finite or non-positive.
    pub fn validate(&self) -> Result<(), RulesError> {
        self.filter.validate()?;
        self.watchdog.validate()?;
        Ok(())
    }
}

/// mtime-based hot-reloader for `monitor-rules.json`.
#[derive(Debug, Clone)]
pub struct RulesLoader {
    path: PathBuf,
    last_mtime: Option<SystemTime>,
}

impl RulesLoader {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            last_mtime: None,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_logged(&self, msg: &str) -> Option<MonitorRules> {
        MonitorRules::from_file(&self.path)
            .inspect_err(|err| warn!(path = %self.path.display(), error = %err, "{msg}"))
            .ok()
    }

    /// Load rules at startup, falling back to built-in defaults if missing or invalid.
    pub fn load_initial(&mut self) -> MonitorRules {
        let Ok(meta) = fs::metadata(&self.path) else {
            return MonitorRules::default();
        };
        self.last_mtime = meta.modified().ok();
        self.load_logged("Failed to load rules; using built-in defaults")
            .unwrap_or_default()
    }

    /// Reload rules if the backing file's mtime changed since the last load.
    pub fn reload_if_changed(&mut self) -> Option<MonitorRules> {
        let modified = fs::metadata(&self.path).ok()?.modified().ok();
        if modified == self.last_mtime {
            return None;
        }
        self.last_mtime = modified;
        self.load_logged("Ignoring invalid rules update")
    }
}
