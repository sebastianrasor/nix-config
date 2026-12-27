//! In-memory shadow state tracking Home Assistant `subscribe_entities` diffs.

use std::collections::{BTreeMap, HashMap};

use chrono::Local;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::rules::HouseholdRules;
use crate::{
    datetime_from_unix_secs, entity_domain, entity_object_id, now_unix_secs, truncate_with_ellipsis,
};

/// Snapshot of a single Home Assistant entity.
#[derive(Debug, Clone, PartialEq)]
pub struct EntityState {
    pub entity_id: String,
    pub state: String,
    pub attributes: Map<String, Value>,
    pub last_changed: f64,
    pub last_updated: f64,
    pub aliases: Vec<String>,
}

impl EntityState {
    /// Construct an entity state with empty attributes/aliases and zero timestamps.
    #[must_use]
    pub fn new(entity_id: impl Into<String>, state: impl Into<String>) -> Self {
        Self {
            entity_id: entity_id.into(),
            state: state.into(),
            attributes: Map::new(),
            last_changed: 0.0,
            last_updated: 0.0,
            aliases: Vec::new(),
        }
    }

    #[must_use]
    pub fn domain(&self) -> &str {
        entity_domain(&self.entity_id)
    }

    #[must_use]
    pub fn friendly_name(&self) -> String {
        attr_or(&self.attributes, "friendly_name", &self.entity_id)
    }

    #[must_use]
    pub fn device_class(&self) -> String {
        attr_or(&self.attributes, "device_class", "")
    }

    #[must_use]
    pub fn unit(&self) -> String {
        attr_or(&self.attributes, "unit_of_measurement", "")
    }
}

/// Lightweight record of a state or tracked-attribute transition emitted by [`ShadowState::apply_event`].
///
/// Does not clone the owning [`EntityState`] so filtered-out updates avoid per-event map/alias clones.
#[derive(Debug, Clone, PartialEq)]
pub struct StateChange {
    pub entity_id: String,
    pub old_state: Option<String>,
    pub new_state: String,
    pub added: bool,
    pub timestamp: f64,
    pub attribute: String,
}

/// Lightweight household context consumed by telemetry filtering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseholdContext {
    pub persons: BTreeMap<String, String>,
    pub sleep_state: String,
    pub alarms: BTreeMap<String, String>,
    pub climate_actions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct EntityPatch {
    #[serde(default, deserialize_with = "present_value")]
    s: Option<Value>,
    #[serde(default)]
    a: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "present_value")]
    lc: Option<Value>,
    #[serde(default, deserialize_with = "present_value")]
    lu: Option<Value>,
}

#[derive(Deserialize)]
struct EntityDiff {
    #[serde(rename = "+", default)]
    plus: Option<EntityPatch>,
    #[serde(rename = "-", default)]
    minus: Option<RemovedDiff>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RemovedDiff {
    Attrs {
        #[serde(default)]
        a: Vec<Value>,
    },
    List(Vec<Value>),
    Other(#[allow(dead_code)] Value),
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// Convert a JSON value to string matching Python `str(value)` for scalar types.
#[must_use]
pub fn py_value_to_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python-like truthiness check used for optional entity attributes.
#[must_use]
pub fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn as_float(value: Option<&Value>, fallback: f64) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(fallback),
        Some(Value::Bool(true)) => 1.0,
        Some(Value::Bool(false)) => 0.0,
        _ => fallback,
    }
}

fn attr_or(attrs: &Map<String, Value>, key: &str, fallback: &str) -> String {
    attrs
        .get(key)
        .filter(|val| is_truthy(val))
        .map_or_else(|| fallback.to_owned(), py_value_to_str)
}

fn attr_trimmed(attrs: &Map<String, Value>, key: &str) -> String {
    attr_or(attrs, key, "").trim().to_owned()
}

fn short_label<'a>(entity_id: &'a str, strip_suffixes: &[&str]) -> &'a str {
    let obj_id = entity_object_id(entity_id);
    strip_suffixes
        .iter()
        .find_map(|suffix| obj_id.strip_suffix(suffix).filter(|p| !p.is_empty()))
        .unwrap_or(obj_id)
}

fn format_domain_states(states: &BTreeMap<String, String>) -> String {
    if states.is_empty() {
        return "none".to_owned();
    }
    states
        .iter()
        .map(|(eid, st)| format!("{}={st}", entity_object_id(eid)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn compact_primary_alias(aliases: &[String], strip_suffixes: &[&str], max_len: usize) -> String {
    let Some(first) = aliases.first() else {
        return String::new();
    };
    let mut text = first.trim();
    if let Some(prefix) = strip_suffixes
        .iter()
        .find_map(|suffix| text.strip_suffix(suffix).filter(|p| !p.is_empty()))
    {
        text = prefix.trim_end();
    }
    truncate_with_ellipsis(text, max_len)
}

/// Maintains a live mirror of Home Assistant entities from compressed diffs.
#[derive(Debug, Default, Clone)]
pub struct ShadowState {
    pub entities: BTreeMap<String, EntityState>,
    pub entity_aliases: HashMap<String, Vec<String>>,
    pub rules: HouseholdRules,
    hvac_last_active: HashMap<String, (String, f64)>,
}

impl ShadowState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_rules(rules: HouseholdRules) -> Self {
        Self {
            rules,
            ..Self::default()
        }
    }

    /// Hot-swap household entity rules while preserving tracked entity state.
    pub fn apply_rules(&mut self, rules: HouseholdRules) {
        self.rules = rules;
    }

    /// Clear entities and HVAC history while preserving cached entity registry aliases.
    pub fn reset(&mut self) {
        self.entities.clear();
        self.hvac_last_active.clear();
    }

    /// Replace known entity registry aliases and update existing entities in place.
    pub fn set_aliases(&mut self, aliases: HashMap<String, Vec<String>>) {
        self.entity_aliases = aliases;
        for (eid, entity) in &mut self.entities {
            entity.aliases = self.entity_aliases.get(eid).cloned().unwrap_or_default();
        }
    }

    /// Apply a compressed `subscribe_entities` event (`a`, `c`, `r`) and return emitted changes.
    pub fn apply_event(&mut self, event: &Value, now: Option<f64>) -> Vec<StateChange> {
        let ts = now.unwrap_or_else(now_unix_secs);
        let mut changes = Vec::new();
        self.apply_added(event, ts, &mut changes);
        self.apply_changed(event, ts, &mut changes);
        self.apply_removed(event);
        changes
    }

    fn apply_added(&mut self, event: &Value, ts: f64, changes: &mut Vec<StateChange>) {
        let Some(added) = event.get("a").and_then(Value::as_object) else {
            return;
        };
        for (entity_id, raw_val) in added {
            let Ok(raw) = EntityPatch::deserialize(raw_val) else {
                continue;
            };
            let lc = as_float(raw.lc.as_ref(), ts);
            let lu = as_float(raw.lu.as_ref(), lc);
            let state = raw.s.as_ref().map_or_else(String::new, py_value_to_str);
            let entity = EntityState {
                entity_id: entity_id.clone(),
                state: state.clone(),
                attributes: raw.a.unwrap_or_default(),
                last_changed: lc,
                last_updated: lu,
                aliases: self
                    .entity_aliases
                    .get(entity_id)
                    .cloned()
                    .unwrap_or_default(),
            };
            self.entities.insert(entity_id.clone(), entity);
            changes.push(StateChange {
                entity_id: entity_id.clone(),
                old_state: None,
                new_state: state,
                added: true,
                timestamp: lu,
                attribute: String::new(),
            });
        }
    }

    fn apply_changed(&mut self, event: &Value, ts: f64, changes: &mut Vec<StateChange>) {
        let Some(diff_entries) = event.get("c").and_then(Value::as_object) else {
            return;
        };
        for (entity_id, diff_val) in diff_entries {
            let Ok(diff) = EntityDiff::deserialize(diff_val) else {
                continue;
            };
            let existing = self.entities.get(entity_id);
            let existed = existing.is_some();
            let old_state = existing.map(|e| e.state.clone());
            let mut attrs = existing.map(|e| e.attributes.clone()).unwrap_or_default();
            let prev_attrs =
                (entity_domain(entity_id) == "climate" && existed).then(|| attrs.clone());
            let prev_changed_at = existing.map_or(ts, |e| e.last_changed);
            let prev_updated_at = existing.map_or(ts, |e| e.last_updated);

            let mut new_state = old_state.clone().unwrap_or_default();
            let mut new_changed_at = prev_changed_at;
            let mut new_updated_at = prev_updated_at;

            if let Some(plus) = diff.plus {
                if let Some(s) = &plus.s {
                    new_state = py_value_to_str(s);
                }
                let attrs_changed = plus.a.as_ref().is_some_and(|pa| !pa.is_empty());
                if let Some(pa) = plus.a {
                    attrs.extend(pa);
                }
                let has_lc = plus.lc.is_some();
                if has_lc {
                    new_changed_at = as_float(plus.lc.as_ref(), prev_changed_at);
                }
                if plus.lu.is_some() {
                    let fallback = if has_lc { new_changed_at } else { ts };
                    new_updated_at = as_float(plus.lu.as_ref(), fallback);
                } else if has_lc {
                    new_changed_at = as_float(plus.lc.as_ref(), ts);
                    new_updated_at = new_changed_at;
                } else if plus.s.is_some() && old_state.as_deref() != Some(new_state.as_str()) {
                    new_changed_at = ts;
                    new_updated_at = ts;
                } else if attrs_changed {
                    new_updated_at = ts;
                }
            }

            match diff.minus {
                Some(RemovedDiff::Attrs { a } | RemovedDiff::List(a)) => {
                    for key in a {
                        attrs.remove(&py_value_to_str(&key));
                    }
                }
                Some(RemovedDiff::Other(_)) | None => {}
            }

            let entity = EntityState {
                entity_id: entity_id.clone(),
                state: new_state.clone(),
                attributes: attrs,
                last_changed: new_changed_at,
                last_updated: new_updated_at,
                aliases: self
                    .entity_aliases
                    .get(entity_id)
                    .cloned()
                    .unwrap_or_default(),
            };
            let state_changed = old_state.as_deref() != Some(new_state.as_str());
            if state_changed {
                changes.push(StateChange {
                    entity_id: entity_id.clone(),
                    old_state,
                    new_state,
                    added: !existed,
                    timestamp: new_updated_at,
                    attribute: String::new(),
                });
            }
            if let Some(prev) = prev_attrs {
                self.record_climate_transitions(
                    entity_id,
                    &prev,
                    &entity.attributes,
                    new_updated_at,
                    changes,
                );
            }
            self.entities.insert(entity_id.clone(), entity);
        }
    }

    fn record_climate_transitions(
        &mut self,
        entity_id: &str,
        prev_attrs: &Map<String, Value>,
        attrs: &Map<String, Value>,
        new_lu: f64,
        changes: &mut Vec<StateChange>,
    ) {
        for attr in ["hvac_action", "fan_mode"] {
            let old_val = attr_trimmed(prev_attrs, attr);
            let new_val = attr_trimmed(attrs, attr);
            if old_val == new_val || (old_val.is_empty() && new_val.is_empty()) {
                continue;
            }
            if attr == "hvac_action" {
                let old_active = matches!(old_val.as_str(), "heating" | "cooling");
                let new_active = matches!(new_val.as_str(), "heating" | "cooling");
                if old_active && !new_active {
                    self.hvac_last_active
                        .insert(entity_id.to_owned(), (old_val.clone(), new_lu));
                } else if new_active {
                    self.hvac_last_active.remove(entity_id);
                }
            }
            changes.push(StateChange {
                entity_id: entity_id.to_owned(),
                old_state: Some(if old_val.is_empty() {
                    "unknown".to_owned()
                } else {
                    old_val
                }),
                new_state: if new_val.is_empty() {
                    "unknown".to_owned()
                } else {
                    new_val
                },
                added: false,
                timestamp: new_lu,
                attribute: attr.to_owned(),
            });
        }
    }

    fn apply_removed(&mut self, event: &Value) {
        let Some(removed) = event.get("r").and_then(Value::as_array) else {
            return;
        };
        for entity_id in removed {
            let key = py_value_to_str(entity_id);
            self.entities.remove(&key);
            self.hvac_last_active.remove(&key);
        }
    }

    fn domain_states(&self, domain: &str) -> BTreeMap<String, String> {
        self.entities
            .iter()
            .filter(|(_, e)| e.domain() == domain)
            .map(|(eid, e)| (eid.clone(), e.state.clone()))
            .collect()
    }

    /// Build the household occupancy/sleep/alarm/HVAC context snapshot.
    #[must_use]
    pub fn household_context(&self) -> HouseholdContext {
        HouseholdContext {
            persons: self.domain_states("person"),
            sleep_state: self
                .entities
                .get(&self.rules.sleep_state_entity)
                .map_or_else(|| "unknown".to_owned(), |e| e.state.clone()),
            alarms: self.domain_states("alarm_control_panel"),
            climate_actions: self
                .entities
                .iter()
                .filter(|(_, e)| e.domain() == "climate")
                .map(|(eid, e)| (eid.clone(), attr_trimmed(&e.attributes, "hvac_action")))
                .collect(),
        }
    }

    /// Format a compact home snapshot suitable for Tier-1 and Tier-2 prompts.
    #[must_use]
    pub fn build_context_summary(&self, now: f64) -> String {
        let mut lines = vec![format!(
            "Time: {}",
            format_local_time(now, "%Y-%m-%d %H:%M:%S %Z (%A)")
        )];
        let ctx = self.household_context();
        lines.push(format!(
            "Household: {} | sleep_state={} | alarm={}",
            format_domain_states(&ctx.persons),
            ctx.sleep_state,
            format_domain_states(&ctx.alarms),
        ));
        let climate_parts = self.build_climate_parts(now);
        if !climate_parts.is_empty() {
            lines.push(format!("Climate: {}", climate_parts.join("; ")));
        }

        let mut buckets = SummaryBuckets::default();
        for (eid, e) in &self.entities {
            buckets.record(eid, e, &self.rules.non_security_cover_suffixes);
        }
        buckets.append_lines(&mut lines);
        lines.join("\n")
    }

    fn build_climate_parts(&self, now: f64) -> Vec<String> {
        let mut parts = Vec::new();
        for (eid, e) in &self.entities {
            if e.domain() != "climate" {
                continue;
            }
            let cur = e
                .attributes
                .get("current_temperature")
                .map_or_else(|| "None".to_owned(), py_value_to_str);
            let action = attr_trimmed(&e.attributes, "hvac_action");
            let fan_mode = attr_trimmed(&e.attributes, "fan_mode");
            let attr_nn = |k| e.attributes.get(k).filter(|v| !v.is_null());
            let sp = match (
                attr_nn("target_temp_low"),
                attr_nn("target_temp_high"),
                attr_nn("temperature"),
            ) {
                (Some(l), Some(h), _) => format!("{}-{}", py_value_to_str(l), py_value_to_str(h)),
                (_, _, Some(t)) => py_value_to_str(t),
                _ => "?".to_owned(),
            };
            let mut details = vec![
                format!("cur={cur}"),
                format!("sp={sp}"),
                format!("hvac_action={action}"),
            ];
            if !fan_mode.is_empty() && fan_mode != "off" {
                details.push(format!("fan={fan_mode}"));
            }
            if !matches!(action.as_str(), "heating" | "cooling")
                && let Some((prev_act, ended_ts)) = self.hvac_last_active.get(eid)
                && (now - ended_ts).is_finite()
            {
                #[allow(clippy::cast_possible_truncation)]
                let ago = (now - ended_ts) as i64;
                if (0..=300).contains(&ago) {
                    details.push(format!("stopped_{prev_act}={ago}s_ago"));
                }
            }
            parts.push(format!(
                "{}={}({})",
                short_label(eid, &[]),
                e.state,
                details.join(", ")
            ));
        }
        parts
    }
}

#[derive(Default)]
struct SummaryBuckets<'a> {
    open_items: Vec<String>,
    unlocked: Vec<String>,
    active_alerts: Vec<String>,
    running: Vec<String>,
    unavailable: Vec<&'a str>,
    temps: Vec<String>,
    power_readings: Vec<(f64, String)>,
}

impl<'a> SummaryBuckets<'a> {
    fn record(&mut self, eid: &'a str, e: &EntityState, non_security_cover_suffixes: &[String]) {
        let dom = e.domain();
        let st = e.state.as_str();
        let dc = e.device_class();

        if matches!(st, "unavailable" | "unknown")
            && matches!(
                dom,
                "binary_sensor"
                    | "lock"
                    | "cover"
                    | "climate"
                    | "vacuum"
                    | "alarm_control_panel"
                    | "sensor"
            )
            && (dom != "sensor" || matches!(dc.as_str(), "temperature" | "humidity" | "power"))
            && !["_battery", "_voltage", "_current"]
                .iter()
                .any(|s| eid.ends_with(s))
        {
            self.unavailable.push(eid);
        }

        match dom {
            "binary_sensor" if st == "on" => {
                if eid.contains("_bypassable") || eid.contains("_fast") {
                    return;
                }
                if matches!(dc.as_str(), "door" | "window" | "garage_door")
                    || eid.ends_with("_fridge_door")
                    || eid.ends_with("_freezer_door")
                {
                    self.open_items.push(short_label(eid, &[]).to_owned());
                } else if matches!(
                    dc.as_str(),
                    "moisture" | "smoke" | "gas" | "problem" | "safety" | "tamper"
                ) {
                    self.active_alerts
                        .push(format!("{}=on", short_label(eid, &[])));
                }
            }
            "cover"
                if !matches!(st, "closed" | "unavailable" | "unknown")
                    && !non_security_cover_suffixes
                        .iter()
                        .any(|suffix| eid.ends_with(suffix.as_str())) =>
            {
                self.open_items
                    .push(format!("{}({st})", short_label(eid, &[])));
            }
            "lock" if !matches!(st, "locked" | "unavailable" | "unknown") => {
                self.unlocked
                    .push(format!("{}({st})", short_label(eid, &[])));
            }
            "alert" if !matches!(st, "idle" | "off" | "unavailable" | "unknown") => {
                self.active_alerts
                    .push(format!("{}={st}", short_label(eid, &[])));
            }
            "vacuum" if !matches!(st, "docked" | "unavailable" | "unknown") => {
                self.running.push(format!("{}={st}", short_label(eid, &[])));
            }
            "input_boolean" if st == "on" && eid.ends_with("_running") => {
                self.running.push(short_label(eid, &[]).to_owned());
            }
            "fan" if st == "on" => self.running.push(short_label(eid, &[]).to_owned()),
            "media_player" if matches!(st, "playing" | "on") => {
                self.running.push(format!("{}={st}", short_label(eid, &[])));
            }
            "sensor" => {
                collect_sensor_summary(
                    eid,
                    e,
                    st,
                    dc.as_str(),
                    &mut self.temps,
                    &mut self.power_readings,
                );
            }
            _ => {}
        }
    }

    fn append_lines(&mut self, lines: &mut Vec<String>) {
        for (label, items, cap) in [
            ("Open", &self.open_items, 12),
            ("Unlocked", &self.unlocked, usize::MAX),
            ("Active faults/alerts", &self.active_alerts, 12),
            ("Active devices", &self.running, 12),
            ("Temps", &self.temps, 16),
        ] {
            if !items.is_empty() {
                lines.push(format!("{label}: {}", join_capped(items, cap)));
            }
        }
        if !self.power_readings.is_empty() {
            self.power_readings.sort_by(|a, b| b.0.total_cmp(&a.0));
            let top: Vec<&str> = self
                .power_readings
                .iter()
                .take(12)
                .map(|(_, s)| s.as_str())
                .collect();
            lines.push(format!("Top power: {}", top.join(", ")));
        }
        if !self.unavailable.is_empty() {
            let preview = self
                .unavailable
                .iter()
                .take(8)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = if self.unavailable.len() > 8 {
                format!(" (+{} more)", self.unavailable.len() - 8)
            } else {
                String::new()
            };
            lines.push(format!(
                "Unavailable({}): {preview}{suffix}",
                self.unavailable.len()
            ));
        }
    }
}

fn collect_sensor_summary(
    eid: &str,
    entity: &EntityState,
    st: &str,
    dc: &str,
    temps: &mut Vec<String>,
    power_readings: &mut Vec<(f64, String)>,
) {
    if dc == "temperature" && !eid.contains("_battery") {
        let skipped = [
            "dew_point",
            "heat_index",
            "wind_chill",
            "apparent_temperature",
        ]
        .iter()
        .any(|sub| eid.contains(sub));
        if !skipped && let Ok(val) = st.trim().parse::<f64>() {
            let label = short_label(
                eid,
                &[
                    "_climate_sensor_temperature",
                    "_temp_hmd_sensor_temperature",
                    "_temperature",
                ],
            );
            temps.push(format!("{label}={val:.1}{}", entity.unit()));
        }
    } else if dc == "power"
        && !eid.contains("_dimmer_power")
        && !eid.contains("_opposite_phase_power")
        && let Ok(watts) = st.trim().parse::<f64>()
        && watts >= 10.0
    {
        let label = short_label(eid, &["_power_top", "_power"]);
        let primary = compact_primary_alias(&entity.aliases, &[" Power"], 48);
        let display = if primary.is_empty() {
            label.to_owned()
        } else {
            format!("{label}({primary})")
        };
        power_readings.push((watts, format!("{display}={watts:.0}W")));
    }
}

fn join_capped(items: &[String], max_items: usize) -> String {
    items
        .iter()
        .take(max_items)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Format a Unix timestamp in seconds using the local timezone.
#[must_use]
pub fn format_local_time(ts: f64, fmt: &str) -> String {
    datetime_from_unix_secs(ts).map_or_else(
        || "?".to_owned(),
        |dt| dt.with_timezone(&Local).format(fmt).to_string(),
    )
}
