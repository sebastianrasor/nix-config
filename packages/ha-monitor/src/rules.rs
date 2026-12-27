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

const fn default_temp_deadband() -> f64 {
    2.0
}
const fn default_humidity_deadband() -> f64 {
    5.0
}
const fn default_power_deadband() -> f64 {
    75.0
}
const fn default_branch_power_deadband() -> f64 {
    150.0
}
const fn default_main_power_deadband() -> f64 {
    500.0
}
const fn default_voltage_deadband() -> f64 {
    3.0
}
const fn default_outlet_active_watts() -> f64 {
    15.0
}
const fn default_main_active_watts() -> f64 {
    200.0
}
fn default_ignored_substrings() -> Vec<String> {
    owned_strings(IGNORED_SUBSTRINGS)
}
fn default_phase_voltage_prefix() -> String {
    "sensor.garage_power_monitor_phase_".to_owned()
}
fn default_total_power_entity() -> String {
    "sensor.garage_power_monitor_total_power".to_owned()
}
fn default_main_power_entities() -> Vec<String> {
    owned_strings(&[
        "sensor.garage_power_monitor_total_power",
        "sensor.garage_power_monitor_phase_a_power",
        "sensor.garage_power_monitor_phase_b_power",
    ])
}
fn default_branch_power_prefix() -> String {
    "sensor.garage_power_monitor_ct_clamp_".to_owned()
}
fn default_non_security_cover_suffixes() -> Vec<String> {
    owned_strings(&["_desk"])
}
fn default_non_urgent_fault_domains() -> Vec<String> {
    owned_strings(&["media_player"])
}

/// Configurable telemetry compression deadbands and entity classification rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterRules {
    #[serde(default = "default_temp_deadband")]
    pub temp_deadband: f64,
    #[serde(default = "default_humidity_deadband")]
    pub humidity_deadband: f64,
    #[serde(default = "default_power_deadband")]
    pub power_deadband: f64,
    #[serde(default = "default_branch_power_deadband")]
    pub branch_power_deadband: f64,
    #[serde(default = "default_main_power_deadband")]
    pub main_power_deadband: f64,
    #[serde(default = "default_voltage_deadband")]
    pub voltage_deadband: f64,
    #[serde(default = "default_outlet_active_watts")]
    pub outlet_active_watts: f64,
    #[serde(default = "default_main_active_watts")]
    pub main_active_watts: f64,
    #[serde(default = "default_ignored_substrings")]
    pub ignored_substrings: Vec<String>,
    #[serde(default = "default_phase_voltage_prefix")]
    pub phase_voltage_prefix: String,
    #[serde(default = "default_total_power_entity")]
    pub total_power_entity: String,
    #[serde(default = "default_main_power_entities")]
    pub main_power_entities: Vec<String>,
    #[serde(default = "default_branch_power_prefix")]
    pub branch_power_prefix: String,
    #[serde(default = "default_non_security_cover_suffixes")]
    pub non_security_cover_suffixes: Vec<String>,
    #[serde(default = "default_non_urgent_fault_domains")]
    pub non_urgent_fault_domains: Vec<String>,
}

impl Default for FilterRules {
    fn default() -> Self {
        Self {
            temp_deadband: default_temp_deadband(),
            humidity_deadband: default_humidity_deadband(),
            power_deadband: default_power_deadband(),
            branch_power_deadband: default_branch_power_deadband(),
            main_power_deadband: default_main_power_deadband(),
            voltage_deadband: default_voltage_deadband(),
            outlet_active_watts: default_outlet_active_watts(),
            main_active_watts: default_main_active_watts(),
            ignored_substrings: default_ignored_substrings(),
            phase_voltage_prefix: default_phase_voltage_prefix(),
            total_power_entity: default_total_power_entity(),
            main_power_entities: default_main_power_entities(),
            branch_power_prefix: default_branch_power_prefix(),
            non_security_cover_suffixes: default_non_security_cover_suffixes(),
            non_urgent_fault_domains: default_non_urgent_fault_domains(),
        }
    }
}

const fn default_door_dwell_seconds() -> f64 {
    600.0
}
const fn default_window_hvac_dwell_seconds() -> f64 {
    1_200.0
}
const fn default_humidity_threshold() -> f64 {
    70.0
}
const fn default_humidity_dwell_seconds() -> f64 {
    2_700.0
}
const fn default_vacuum_error_dwell_seconds() -> f64 {
    10_800.0
}
const fn default_appliance_running_dwell_seconds() -> f64 {
    14_400.0
}
const fn default_flatline_seconds() -> f64 {
    28_800.0
}
const fn default_repeat_cooldown_seconds() -> f64 {
    43_200.0
}
fn default_garage_cover_entities() -> Vec<String> {
    owned_strings(&["cover.garage_door"])
}
fn default_skip_flatline_substrings() -> Vec<String> {
    owned_strings(SKIP_FLATLINE_SUBSTRINGS)
}

/// Configurable synthetic watchdog dwell, flatline, and cooldown rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchdogRules {
    #[serde(default = "default_door_dwell_seconds")]
    pub door_dwell_seconds: f64,
    #[serde(default = "default_window_hvac_dwell_seconds")]
    pub window_hvac_dwell_seconds: f64,
    #[serde(default = "default_humidity_threshold")]
    pub humidity_threshold: f64,
    #[serde(default = "default_humidity_dwell_seconds")]
    pub humidity_dwell_seconds: f64,
    #[serde(default = "default_vacuum_error_dwell_seconds")]
    pub vacuum_error_dwell_seconds: f64,
    #[serde(default = "default_appliance_running_dwell_seconds")]
    pub appliance_running_dwell_seconds: f64,
    #[serde(default = "default_flatline_seconds")]
    pub flatline_seconds: f64,
    #[serde(default = "default_repeat_cooldown_seconds")]
    pub repeat_cooldown_seconds: f64,
    #[serde(default = "default_garage_cover_entities")]
    pub garage_cover_entities: Vec<String>,
    #[serde(default = "default_skip_flatline_substrings")]
    pub skip_flatline_substrings: Vec<String>,
}

impl Default for WatchdogRules {
    fn default() -> Self {
        Self {
            door_dwell_seconds: default_door_dwell_seconds(),
            window_hvac_dwell_seconds: default_window_hvac_dwell_seconds(),
            humidity_threshold: default_humidity_threshold(),
            humidity_dwell_seconds: default_humidity_dwell_seconds(),
            vacuum_error_dwell_seconds: default_vacuum_error_dwell_seconds(),
            appliance_running_dwell_seconds: default_appliance_running_dwell_seconds(),
            flatline_seconds: default_flatline_seconds(),
            repeat_cooldown_seconds: default_repeat_cooldown_seconds(),
            garage_cover_entities: default_garage_cover_entities(),
            skip_flatline_substrings: default_skip_flatline_substrings(),
        }
    }
}

fn default_sleep_state_entity() -> String {
    "input_select.sleep_state".to_owned()
}
fn default_feedback_entity() -> String {
    "input_text.ha_monitor_feedback".to_owned()
}

/// Configurable household identity entities used by `ShadowState` and feedback learning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HouseholdRules {
    #[serde(default = "default_sleep_state_entity")]
    pub sleep_state_entity: String,
    #[serde(default = "default_feedback_entity")]
    pub feedback_entity: String,
    #[serde(default = "default_non_security_cover_suffixes")]
    pub non_security_cover_suffixes: Vec<String>,
}

impl Default for HouseholdRules {
    fn default() -> Self {
        Self {
            sleep_state_entity: default_sleep_state_entity(),
            feedback_entity: default_feedback_entity(),
            non_security_cover_suffixes: default_non_security_cover_suffixes(),
        }
    }
}

/// Top-level externalized rules schema (`monitor-rules.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorRules {
    #[serde(default)]
    pub filter: FilterRules,
    #[serde(default)]
    pub watchdog: WatchdogRules,
    #[serde(default)]
    pub household: HouseholdRules,
}

fn require_positive_finite(field: &'static str, value: f64) -> Result<(), RulesError> {
    if !value.is_finite() || value <= 0.0 {
        return Err(RulesError::InvalidValue {
            field,
            reason: format!("expected positive finite number, got {value}"),
        });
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
        require_positive_finite("filter.temp_deadband", self.temp_deadband)?;
        require_positive_finite("filter.humidity_deadband", self.humidity_deadband)?;
        require_positive_finite("filter.power_deadband", self.power_deadband)?;
        require_positive_finite("filter.branch_power_deadband", self.branch_power_deadband)?;
        require_positive_finite("filter.main_power_deadband", self.main_power_deadband)?;
        require_positive_finite("filter.voltage_deadband", self.voltage_deadband)?;
        require_positive_finite("filter.outlet_active_watts", self.outlet_active_watts)?;
        require_positive_finite("filter.main_active_watts", self.main_active_watts)?;
        Ok(())
    }
}

impl WatchdogRules {
    /// Validate numeric invariants on watchdog thresholds.
    ///
    /// # Errors
    ///
    /// Returns [`RulesError::InvalidValue`] if any threshold is non-finite or non-positive.
    pub fn validate(&self) -> Result<(), RulesError> {
        require_positive_finite("watchdog.door_dwell_seconds", self.door_dwell_seconds)?;
        require_positive_finite(
            "watchdog.window_hvac_dwell_seconds",
            self.window_hvac_dwell_seconds,
        )?;
        require_positive_finite("watchdog.humidity_threshold", self.humidity_threshold)?;
        require_positive_finite(
            "watchdog.humidity_dwell_seconds",
            self.humidity_dwell_seconds,
        )?;
        require_positive_finite(
            "watchdog.vacuum_error_dwell_seconds",
            self.vacuum_error_dwell_seconds,
        )?;
        require_positive_finite(
            "watchdog.appliance_running_dwell_seconds",
            self.appliance_running_dwell_seconds,
        )?;
        require_positive_finite("watchdog.flatline_seconds", self.flatline_seconds)?;
        require_positive_finite(
            "watchdog.repeat_cooldown_seconds",
            self.repeat_cooldown_seconds,
        )?;
        Ok(())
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

    /// Load rules at startup, falling back to built-in defaults if the file does not exist or
    /// fails validation.
    pub fn load_initial(&mut self) -> MonitorRules {
        let Ok(meta) = fs::metadata(&self.path) else {
            return MonitorRules::default();
        };
        self.last_mtime = meta.modified().ok();
        match MonitorRules::from_file(&self.path) {
            Ok(rules) => rules,
            Err(err) => {
                warn!(
                    "Failed to load rules from {}; using built-in defaults: {err}",
                    self.path.display()
                );
                MonitorRules::default()
            }
        }
    }

    /// Reload rules if the backing file's mtime changed since the last load.
    ///
    /// Invalid edits are logged and ignored so the daemon keeps running with last-known-good rules.
    pub fn reload_if_changed(&mut self) -> Option<MonitorRules> {
        let meta = fs::metadata(&self.path).ok()?;
        let modified = meta.modified().ok();
        if modified == self.last_mtime {
            return None;
        }
        self.last_mtime = modified;
        match MonitorRules::from_file(&self.path) {
            Ok(rules) => Some(rules),
            Err(err) => {
                warn!(
                    "Ignoring invalid rules update in {}: {err}",
                    self.path.display()
                );
                None
            }
        }
    }
}
