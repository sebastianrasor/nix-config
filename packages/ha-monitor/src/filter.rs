//! Pure telemetry compression filter (zero anomaly classification).

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use aho_corasick::AhoCorasick;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::rules::FilterRules;
use crate::state::{EntityState, HouseholdContext, StateChange};

pub const IGNORED_DOMAINS: &[&str] = &[
    "select",
    "number",
    "button",
    "update",
    "event",
    "scene",
    "script",
    "automation",
    "zone",
    "sun",
    "conversation",
    "stt",
    "tts",
    "camera",
    "weather",
    "notify",
    "counter",
    "input_datetime",
    "input_text",
];

pub const KEPT_DISCRETE_DOMAINS: &[&str] = &[
    "binary_sensor",
    "lock",
    "cover",
    "vacuum",
    "climate",
    "alarm_control_panel",
    "person",
    "device_tracker",
    "input_select",
    "input_boolean",
    "fan",
    "media_player",
    "alert",
    "light",
    "switch",
];

pub const IGNORED_SUBSTRINGS: &[&str] = &[
    "_battery",
    "_current",
    "_active_current",
    "_dimmer_power",
    "_identify",
    "_linkquality",
    "_rssi",
    "_lqi",
    "_led_",
    "_light_rgb_indicator",
    "_transition",
    "_bypassable",
    "_fast",
    "_opposite_phase_power",
    "_daily_energy",
    "_monthly_energy",
    "_frequency",
    "_phase_angle",
    "_wi_fi_signal",
    "_wifi_signal",
    "_ip_address",
    "_pressure",
    "_uptime",
    "_esphome_version",
];

/// Substrings that indicate telemetry noise on `sensor` entities without suppressing
/// fault/alert entities in discrete domains (e.g., `binary_sensor.ups_current_fault`).
const SENSOR_SCOPED_IGNORED_SUBSTRINGS: &[&str] =
    &["_battery", "_current", "_active_current", "_pressure"];

pub const FAULT_STATES: &[&str] = &[
    "unavailable",
    "unknown",
    "error",
    "problem",
    "alarm_triggered",
    "triggered",
];

pub const URGENT_DEVICE_CLASSES: &[&str] =
    &["moisture", "smoke", "gas", "problem", "safety", "tamper"];

pub const URGENT_DOMAINS: &[&str] = &["alarm_control_panel", "lock", "cover", "alert"];

/// Category of a filtered semantic event passed to the coalescer and Tier-1/Tier-2 pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    StateChange,
    DwellExceeded,
    SensorFlatlined,
    WatchPersisted,
}

impl EventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StateChange => "state_change",
            Self::DwellExceeded => "dwell_exceeded",
            Self::SensorFlatlined => "sensor_flatlined",
            Self::WatchPersisted => "watch_persisted",
        }
    }
}

/// Error returned when parsing an unrecognized [`EventKind`] label.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown event kind '{0}'")]
pub struct ParseEventKindError(pub String);

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EventKind {
    type Err = ParseEventKindError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "state_change" => Ok(Self::StateChange),
            "dwell_exceeded" => Ok(Self::DwellExceeded),
            "sensor_flatlined" => Ok(Self::SensorFlatlined),
            "watch_persisted" => Ok(Self::WatchPersisted),
            other => Err(ParseEventKindError(other.to_owned())),
        }
    }
}

/// Filtered, formatted event ready for episode coalescing and LLM inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticEvent {
    pub timestamp: DateTime<Utc>,
    pub entity_id: String,
    pub friendly_name: String,
    pub kind: EventKind,
    pub old_state: Option<String>,
    pub new_state: String,
    pub detail: String,
    pub urgent: bool,
    pub aliases: Vec<String>,
}

fn is_fridge_power(entity_id: &str) -> bool {
    entity_id.contains("fridge")
        && (entity_id.ends_with("_power") || entity_id.ends_with("_power_top"))
}

fn parse_float(value: &str) -> Option<f64> {
    value.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn format_with_unit(value: Option<&str>, unit: &str) -> String {
    let Some(val) = value else {
        return "none".to_owned();
    };
    if unit.is_empty() || FAULT_STATES.contains(&val) {
        val.to_owned()
    } else {
        format!("{val}{unit}")
    }
}

fn format_sensor_value(value: Option<&str>, device_class: &str, unit: &str) -> String {
    let Some(val) = value else {
        return "none".to_owned();
    };
    if FAULT_STATES.contains(&val) {
        return val.to_owned();
    }
    let Some(num) = parse_float(val) else {
        return format_with_unit(Some(val), unit);
    };
    match device_class {
        "power" if num.abs() >= 10.0 => format!("{num:.0}{unit}"),
        "power" | "temperature" | "humidity" | "voltage" => format!("{num:.1}{unit}"),
        _ => format_with_unit(Some(val), unit),
    }
}

fn build_matchers(patterns: &[String]) -> (AhoCorasick, AhoCorasick) {
    let mut general = Vec::new();
    let mut sensor_only = Vec::new();
    for pat in patterns {
        if pat.is_empty() {
            continue;
        }
        if SENSOR_SCOPED_IGNORED_SUBSTRINGS.contains(&pat.as_str()) {
            sensor_only.push(pat.as_str());
        } else {
            general.push(pat.as_str());
        }
    }
    (
        AhoCorasick::new(general).expect("valid literal substring matcher"),
        AhoCorasick::new(sensor_only).expect("valid sensor substring matcher"),
    )
}

/// Strips config chatter and numeric micro-jitter without dropping real events.
#[derive(Debug, Clone)]
pub struct TelemetryFilter {
    rules: FilterRules,
    ignored_matcher: AhoCorasick,
    sensor_ignored_matcher: AhoCorasick,
    last_emitted_numeric: HashMap<String, f64>,
}

impl Default for TelemetryFilter {
    fn default() -> Self {
        Self::with_rules(FilterRules::default())
    }
}

impl TelemetryFilter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_rules(rules: FilterRules) -> Self {
        let (ignored_matcher, sensor_ignored_matcher) = build_matchers(&rules.ignored_substrings);
        Self {
            rules,
            ignored_matcher,
            sensor_ignored_matcher,
            last_emitted_numeric: HashMap::new(),
        }
    }

    /// Hot-swap filter rules while preserving tracked numeric baselines.
    pub fn apply_rules(&mut self, rules: FilterRules) {
        let (ignored_matcher, sensor_ignored_matcher) = build_matchers(&rules.ignored_substrings);
        self.ignored_matcher = ignored_matcher;
        self.sensor_ignored_matcher = sensor_ignored_matcher;
        self.rules = rules;
    }

    fn is_phase_voltage(&self, entity_id: &str) -> bool {
        !self.rules.phase_voltage_prefix.is_empty()
            && entity_id.starts_with(&self.rules.phase_voltage_prefix)
            && entity_id.ends_with("_voltage")
    }

    fn is_main_power(&self, entity_id: &str) -> bool {
        self.rules
            .main_power_entities
            .iter()
            .any(|eid| eid == entity_id)
    }

    fn is_branch_power(&self, entity_id: &str) -> bool {
        !self.rules.branch_power_prefix.is_empty()
            && entity_id.starts_with(&self.rules.branch_power_prefix)
            && entity_id.ends_with("_power")
            && !self.is_main_power(entity_id)
    }

    /// Filter a single [`StateChange`] borrowing its [`EntityState`] to avoid cloning filtered-out entities.
    pub fn process(
        &mut self,
        change: &StateChange,
        entity: &EntityState,
        household_ctx: &HouseholdContext,
        known_entity: impl Fn(&str) -> bool,
    ) -> Option<SemanticEvent> {
        if change.added {
            // Seed baseline numeric value without generating startup noise.
            if change.attribute.is_none()
                && entity.domain() == "sensor"
                && let Some(val) = parse_float(&change.new_state)
            {
                self.last_emitted_numeric
                    .insert(change.entity_id.clone(), val);
            }
            return None;
        }

        let eid = change.entity_id.as_str();
        let dom = entity.domain();
        let dc = entity.device_class();

        if IGNORED_DOMAINS.contains(&dom) || self.ignored_matcher.is_match(eid) {
            return None;
        }
        if dom == "sensor"
            && (self.sensor_ignored_matcher.is_match(eid)
                || (eid.contains("_voltage") && !self.is_phase_voltage(eid)))
        {
            return None;
        }

        let is_fault_transition = FAULT_STATES.contains(&change.new_state.as_str())
            || change
                .old_state
                .as_deref()
                .is_some_and(|s| FAULT_STATES.contains(&s));

        // Suppress raw Aqara P2 motion sensors when a filtered twin exists.
        if dom == "binary_sensor"
            && eid.ends_with("_motion_sensor_occupancy")
            && !is_fault_transition
        {
            let twin_direct = format!("{eid}_filtered");
            let twin_short = format!("{}_filtered", eid.strip_suffix("_occupancy").unwrap_or(eid));
            if known_entity(&twin_direct) || known_entity(&twin_short) {
                return None;
            }
        }

        if KEPT_DISCRETE_DOMAINS.contains(&dom) {
            return Some(self.make_event(change, entity, household_ctx, is_fault_transition));
        }

        if dom == "sensor" {
            return self.process_sensor(change, entity, dc, household_ctx, is_fault_transition);
        }

        None
    }

    fn process_sensor(
        &mut self,
        change: &StateChange,
        entity: &EntityState,
        dc: &str,
        household_ctx: &HouseholdContext,
        is_fault_transition: bool,
    ) -> Option<SemanticEvent> {
        let eid = change.entity_id.as_str();
        if !matches!(dc, "temperature" | "humidity" | "power" | "voltage") {
            return is_fault_transition
                .then(|| self.make_event(change, entity, household_ctx, true));
        }
        if dc == "voltage" && !self.is_phase_voltage(eid) {
            return None;
        }
        if is_fault_transition {
            match parse_float(&change.new_state) {
                Some(new_num) => {
                    self.last_emitted_numeric.insert(eid.to_owned(), new_num);
                }
                None => {
                    self.last_emitted_numeric.remove(eid);
                }
            }
            return Some(self.make_event(change, entity, household_ctx, true));
        }

        let new_num = parse_float(&change.new_state)?;
        let last_num = if let Some(prev) = self.last_emitted_numeric.get(eid) {
            *prev
        } else {
            let Some(old_num) = change.old_state.as_deref().and_then(parse_float) else {
                self.last_emitted_numeric.insert(eid.to_owned(), new_num);
                return None;
            };
            self.last_emitted_numeric.insert(eid.to_owned(), old_num);
            old_num
        };

        if !self.exceeds_deadband(eid, dc, last_num, new_num) {
            return None;
        }
        self.last_emitted_numeric.insert(eid.to_owned(), new_num);
        Some(self.make_event(change, entity, household_ctx, false))
    }

    fn exceeds_deadband(
        &self,
        entity_id: &str,
        device_class: &str,
        old_val: f64,
        new_val: f64,
    ) -> bool {
        let delta = (new_val - old_val).abs();
        let crossed = |threshold: f64| (old_val < threshold) != (new_val < threshold);
        match device_class {
            "temperature" => delta >= self.rules.temp_deadband,
            "humidity" => delta >= self.rules.humidity_deadband,
            "voltage" => delta >= self.rules.voltage_deadband,
            "power" if self.is_main_power(entity_id) => {
                delta >= self.rules.main_power_deadband
                    || (entity_id == self.rules.total_power_entity
                        && crossed(self.rules.main_active_watts))
            }
            "power" if self.is_branch_power(entity_id) || is_fridge_power(entity_id) => {
                delta >= self.rules.branch_power_deadband
            }
            "power" => {
                delta >= self.rules.power_deadband || crossed(self.rules.outlet_active_watts)
            }
            _ => delta > 0.0,
        }
    }

    fn make_event(
        &self,
        change: &StateChange,
        entity: &EntityState,
        household_ctx: &HouseholdContext,
        is_fault_transition: bool,
    ) -> SemanticEvent {
        let rules = &self.rules;
        let dom = entity.domain();
        let dc = entity.device_class();
        let anyone_home =
            household_ctx.persons.is_empty() || household_ctx.persons.values().any(|s| s == "home");
        let away = !anyone_home || household_ctx.alarms.values().any(|s| s == "armed_away");
        let asleep = household_ctx.sleep_state == "Asleep";
        let non_sec_cover = rules
            .non_security_cover_suffixes
            .iter()
            .any(|s| change.entity_id.ends_with(s.as_str()));
        let non_urgent_fault =
            non_sec_cover || rules.non_urgent_fault_domains.iter().any(|d| d == dom);
        let entry = dom == "binary_sensor"
            && matches!(dc, "door" | "window" | "garage_door" | "opening" | "lock");
        let motion = dom == "binary_sensor" && matches!(dc, "motion" | "occupancy" | "presence");
        let entering_fault =
            is_fault_transition && FAULT_STATES.contains(&change.new_state.as_str());

        let urgent = if change.attribute.is_none() {
            URGENT_DEVICE_CLASSES.contains(&dc)
                || matches!(dom, "alarm_control_panel" | "alert")
                || (dom == "cover" && !non_sec_cover)
                || (entering_fault && !non_urgent_fault)
                || ((asleep || away)
                    && (matches!(dom, "lock" | "person") || (entry && change.new_state == "on")))
                || (away && motion && change.new_state == "on")
        } else {
            entering_fault
        };

        let unit = entity.unit();
        let detail = change.attribute.as_deref().map_or_else(
            || {
                let fmt = |v: Option<&str>| {
                    if dom == "sensor"
                        && matches!(dc, "power" | "temperature" | "humidity" | "voltage")
                    {
                        format_sensor_value(v, dc, unit)
                    } else {
                        format_with_unit(v, unit)
                    }
                };
                format!(
                    "{} -> {}",
                    fmt(change.old_state.as_deref()),
                    fmt(Some(&change.new_state))
                )
            },
            |attr| {
                format!(
                    "{attr}: {} -> {}",
                    change.old_state.as_deref().unwrap_or("none"),
                    change.new_state
                )
            },
        );

        SemanticEvent {
            timestamp: change.timestamp,
            entity_id: change.entity_id.clone(),
            friendly_name: entity.friendly_name().into_owned(),
            kind: EventKind::StateChange,
            old_state: change.old_state.clone(),
            new_state: change.new_state.clone(),
            detail,
            urgent,
            aliases: entity.aliases.clone(),
        }
    }
}
