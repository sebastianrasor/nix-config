//! Pure telemetry compression filter (zero anomaly classification).

use std::collections::HashMap;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    StateChange,
    DwellExceeded,
    SensorFlatlined,
}

impl EventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StateChange => "state_change",
            Self::DwellExceeded => "dwell_exceeded",
            Self::SensorFlatlined => "sensor_flatlined",
        }
    }
}

/// Filtered, formatted event ready for episode coalescing and LLM inspection.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticEvent {
    pub timestamp: f64,
    pub entity_id: String,
    pub friendly_name: String,
    pub kind: EventKind,
    pub old_state: Option<String>,
    pub new_state: String,
    pub detail: String,
    pub urgent: bool,
    pub aliases: Vec<String>,
}

fn is_power_monitor_phase_voltage(entity_id: &str) -> bool {
    entity_id.starts_with("sensor.garage_power_monitor_phase_") && entity_id.ends_with("_voltage")
}

fn is_power_monitor_main_power(entity_id: &str) -> bool {
    matches!(
        entity_id,
        "sensor.garage_power_monitor_total_power"
            | "sensor.garage_power_monitor_phase_a_power"
            | "sensor.garage_power_monitor_phase_b_power"
    )
}

fn is_power_monitor_branch_power(entity_id: &str) -> bool {
    entity_id.starts_with("sensor.garage_power_monitor_ct_clamp_")
        && entity_id.ends_with("_power")
        && !is_power_monitor_main_power(entity_id)
}

fn is_fridge_power(entity_id: &str) -> bool {
    entity_id.contains("fridge")
        && (entity_id.ends_with("_power") || entity_id.ends_with("_power_top"))
}

fn parse_float(value: Option<&str>) -> Option<f64> {
    value?.trim().parse::<f64>().ok()
}

fn format_with_unit(value: Option<&str>, unit: &str) -> String {
    let Some(val) = value else {
        return "None".to_owned();
    };
    if unit.is_empty() || FAULT_STATES.contains(&val) {
        val.to_owned()
    } else {
        format!("{val}{unit}")
    }
}

fn format_sensor_value(value: Option<&str>, device_class: &str, unit: &str) -> String {
    let Some(val) = value else {
        return "None".to_owned();
    };
    if FAULT_STATES.contains(&val) {
        return val.to_owned();
    }
    let Some(num) = parse_float(Some(val)) else {
        return format_with_unit(Some(val), unit);
    };
    match device_class {
        "power" if num.abs() >= 10.0 => format!("{num:.0}{unit}"),
        "power" | "temperature" | "humidity" | "voltage" => format!("{num:.1}{unit}"),
        _ => format_with_unit(Some(val), unit),
    }
}

/// Strips config chatter and numeric micro-jitter without dropping real events.
#[derive(Debug, Clone)]
pub struct TelemetryFilter {
    pub temp_deadband: f64,
    pub humidity_deadband: f64,
    pub power_deadband: f64,
    pub branch_power_deadband: f64,
    pub main_power_deadband: f64,
    pub voltage_deadband: f64,
    pub outlet_active_watts: f64,
    pub main_active_watts: f64,
    last_emitted_numeric: HashMap<String, f64>,
}

impl Default for TelemetryFilter {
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
            last_emitted_numeric: HashMap::new(),
        }
    }
}

impl TelemetryFilter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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
            if change.attribute.is_empty()
                && entity.domain() == "sensor"
                && let Some(val) = parse_float(Some(&change.new_state))
            {
                self.last_emitted_numeric
                    .insert(change.entity_id.clone(), val);
            }
            return None;
        }

        let eid = change.entity_id.as_str();
        let dom = entity.domain();
        let dc = entity.device_class();

        if IGNORED_DOMAINS.contains(&dom) {
            return None;
        }
        if IGNORED_SUBSTRINGS.iter().any(|sub| eid.contains(sub)) {
            return None;
        }
        if eid.contains("_voltage") && !is_power_monitor_phase_voltage(eid) {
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
            return Some(make_event(
                change,
                entity,
                household_ctx,
                is_fault_transition,
            ));
        }

        if dom == "sensor" {
            if !matches!(
                dc.as_str(),
                "temperature" | "humidity" | "power" | "voltage"
            ) {
                return is_fault_transition
                    .then(|| make_event(change, entity, household_ctx, is_fault_transition));
            }
            if dc == "voltage" && !is_power_monitor_phase_voltage(eid) {
                return None;
            }
            if is_fault_transition {
                if let Some(new_num) = parse_float(Some(&change.new_state)) {
                    self.last_emitted_numeric.insert(eid.to_owned(), new_num);
                } else {
                    self.last_emitted_numeric.remove(eid);
                }
                return Some(make_event(
                    change,
                    entity,
                    household_ctx,
                    is_fault_transition,
                ));
            }

            let new_num = parse_float(Some(&change.new_state))?;
            let last_num = if let Some(prev) = self.last_emitted_numeric.get(eid) {
                *prev
            } else {
                let Some(old_num) = parse_float(change.old_state.as_deref()) else {
                    self.last_emitted_numeric.insert(eid.to_owned(), new_num);
                    return None;
                };
                self.last_emitted_numeric.insert(eid.to_owned(), old_num);
                old_num
            };

            if !self.exceeds_deadband(eid, dc.as_str(), last_num, new_num) {
                return None;
            }
            self.last_emitted_numeric.insert(eid.to_owned(), new_num);
            return Some(make_event(change, entity, household_ctx, false));
        }

        None
    }

    fn exceeds_deadband(
        &self,
        entity_id: &str,
        device_class: &str,
        old_val: f64,
        new_val: f64,
    ) -> bool {
        let delta = (new_val - old_val).abs();
        match device_class {
            "temperature" => delta >= self.temp_deadband,
            "humidity" => delta >= self.humidity_deadband,
            "voltage" => delta >= self.voltage_deadband,
            "power" => {
                if is_power_monitor_main_power(entity_id) {
                    if entity_id == "sensor.garage_power_monitor_total_power" {
                        return delta >= self.main_power_deadband
                            || ((old_val < self.main_active_watts)
                                != (new_val < self.main_active_watts));
                    }
                    return delta >= self.main_power_deadband;
                }
                if is_power_monitor_branch_power(entity_id) || is_fridge_power(entity_id) {
                    return delta >= self.branch_power_deadband;
                }
                if delta >= self.power_deadband {
                    return true;
                }
                (old_val < self.outlet_active_watts) != (new_val < self.outlet_active_watts)
            }
            _ => delta > 0.0,
        }
    }
}

fn make_event(
    change: &StateChange,
    entity: &EntityState,
    household_ctx: &HouseholdContext,
    is_fault_transition: bool,
) -> SemanticEvent {
    let dom = entity.domain();
    let dc = entity.device_class();
    let anyone_home =
        household_ctx.persons.is_empty() || household_ctx.persons.values().any(|s| s == "home");
    let armed_away = household_ctx.alarms.values().any(|s| s == "armed_away");
    let away_or_armed_away = !anyone_home || armed_away;
    let asleep = household_ctx.sleep_state == "Asleep";
    let is_security_cover = dom == "cover" && !change.entity_id.ends_with("_desk");
    let is_non_urgent_fault_entity = change.entity_id.ends_with("_desk") || dom == "media_player";
    let is_entry_sensor = dom == "binary_sensor"
        && matches!(
            dc.as_str(),
            "door" | "window" | "garage_door" | "opening" | "lock"
        );
    let is_motion_sensor =
        dom == "binary_sensor" && matches!(dc.as_str(), "motion" | "occupancy" | "presence");
    let entering_fault = is_fault_transition && FAULT_STATES.contains(&change.new_state.as_str());

    let urgent = if change.attribute.is_empty() {
        URGENT_DEVICE_CLASSES.contains(&dc.as_str())
            || matches!(dom, "alarm_control_panel" | "alert")
            || is_security_cover
            || (entering_fault && !is_non_urgent_fault_entity)
            || ((asleep || away_or_armed_away)
                && (matches!(dom, "lock" | "person")
                    || (is_entry_sensor && change.new_state == "on")))
            || (away_or_armed_away && is_motion_sensor && change.new_state == "on")
    } else {
        entering_fault
    };

    let unit = entity.unit();
    let detail = if !change.attribute.is_empty() {
        format!(
            "{}: {} -> {}",
            change.attribute,
            change.old_state.as_deref().unwrap_or("None"),
            change.new_state
        )
    } else if dom == "sensor"
        && matches!(
            dc.as_str(),
            "power" | "temperature" | "humidity" | "voltage"
        )
    {
        format!(
            "{} -> {}",
            format_sensor_value(change.old_state.as_deref(), dc.as_str(), &unit),
            format_sensor_value(Some(&change.new_state), dc.as_str(), &unit),
        )
    } else {
        format!(
            "{} -> {}",
            format_with_unit(change.old_state.as_deref(), &unit),
            format_with_unit(Some(&change.new_state), &unit),
        )
    };

    SemanticEvent {
        timestamp: change.timestamp,
        entity_id: change.entity_id.clone(),
        friendly_name: entity.friendly_name(),
        kind: EventKind::StateChange,
        old_state: change.old_state.clone(),
        new_state: change.new_state.clone(),
        detail,
        urgent,
        aliases: entity.aliases.clone(),
    }
}
