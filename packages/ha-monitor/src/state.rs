//! In-memory shadow state tracking Home Assistant `subscribe_entities` diffs.

use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value};
use tracing::warn;

use crate::filter::URGENT_DEVICE_CLASSES;
use crate::rules::{DEFAULT_PHASE_VOLTAGE_PREFIX, HouseholdRules};
use crate::{
    DERIVED_TEMP_SUBSTRINGS, datetime_from_unix_secs, entity_domain, entity_object_id,
    format_local_time, is_fridge_or_freezer_door, json_scalar_to_str, truncate_with_ellipsis,
};

/// Snapshot of a single Home Assistant entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityState {
    pub entity_id: String,
    pub state: String,
    pub attributes: Map<String, Value>,
    pub last_changed: DateTime<Utc>,
    pub last_updated: DateTime<Utc>,
    pub aliases: Vec<String>,
}

impl EntityState {
    /// Construct an entity state with empty attributes/aliases and Unix epoch timestamps.
    #[must_use]
    pub fn new(entity_id: impl Into<String>, state: impl Into<String>) -> Self {
        Self {
            entity_id: entity_id.into(),
            state: state.into(),
            attributes: Map::new(),
            last_changed: DateTime::UNIX_EPOCH,
            last_updated: DateTime::UNIX_EPOCH,
            aliases: Vec::new(),
        }
    }

    #[must_use]
    pub fn domain(&self) -> &str {
        entity_domain(&self.entity_id)
    }

    #[must_use]
    pub fn friendly_name(&self) -> Cow<'_, str> {
        self.attributes
            .get("friendly_name")
            .filter(|val| is_present_attr(val))
            .map_or_else(
                || Cow::Borrowed(self.entity_id.as_str()),
                json_scalar_to_str,
            )
    }

    #[must_use]
    pub fn device_class(&self) -> &str {
        self.attributes
            .get("device_class")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    #[must_use]
    pub fn unit(&self) -> &str {
        self.attributes
            .get("unit_of_measurement")
            .and_then(Value::as_str)
            .unwrap_or("")
    }
}

/// Lightweight record of a state or tracked-attribute transition emitted by [`ShadowState::apply_event`].
///
/// Does not clone the owning [`EntityState`] so filtered-out updates avoid per-event map/alias clones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateChange {
    pub entity_id: String,
    pub old_state: Option<String>,
    pub new_state: String,
    pub added: bool,
    pub timestamp: DateTime<Utc>,
    pub attribute: Option<String>,
}

/// Lightweight household context consumed by telemetry filtering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseholdContext {
    pub persons: BTreeMap<String, String>,
    pub sleep_state: String,
    pub alarms: BTreeMap<String, String>,
    pub climate_actions: BTreeMap<String, String>,
}

/// Typed Home Assistant `subscribe_entities` diff event (`a`, `c`, `r`).
#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
pub struct EntitiesEvent {
    #[serde(default, deserialize_with = "deserialize_lossy_map")]
    a: BTreeMap<String, EntityPatch>,
    #[serde(default, deserialize_with = "deserialize_lossy_map")]
    c: BTreeMap<String, EntityDiff>,
    #[serde(default, deserialize_with = "deserialize_lossy_strings")]
    r: Vec<String>,
}

fn deserialize_lossy_map<'de, D, T>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    struct LossyMapVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: DeserializeOwned> Visitor<'de> for LossyMapVisitor<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of entity_id to entity entry or null")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(BTreeMap::new())
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(BTreeMap::new())
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((entity_id, entry)) = map.next_entry::<String, Value>()? {
                match T::deserialize(entry) {
                    Ok(parsed) => {
                        out.insert(entity_id, parsed);
                    }
                    Err(err) => {
                        warn!(
                            entity_id = %entity_id,
                            error = %err,
                            "Ignoring malformed entity entry in subscribe_entities event"
                        );
                    }
                }
            }
            Ok(out)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            warn!("Ignoring non-object array map field in subscribe_entities event");
            Ok(BTreeMap::new())
        }

        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            warn!(
                kind = v,
                "Ignoring non-object map field in subscribe_entities event"
            );
            Ok(BTreeMap::new())
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            warn!(
                kind = v,
                "Ignoring non-object map field in subscribe_entities event"
            );
            Ok(BTreeMap::new())
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            warn!(
                kind = v,
                "Ignoring non-object map field in subscribe_entities event"
            );
            Ok(BTreeMap::new())
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            warn!(
                kind = v,
                "Ignoring non-object map field in subscribe_entities event"
            );
            Ok(BTreeMap::new())
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            warn!(
                kind = v,
                "Ignoring non-object map field in subscribe_entities event"
            );
            Ok(BTreeMap::new())
        }
    }

    deserializer.deserialize_any(LossyMapVisitor(std::marker::PhantomData))
}

fn deserialize_lossy_strings<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let mut out = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                if let Value::String(s) = item {
                    out.push(s);
                } else {
                    warn!(
                        entry = %item,
                        "Ignoring non-string entry in subscribe_entities removal list"
                    );
                }
            }
        }
        Value::Null => {}
        other => {
            warn!(
                kind = %other,
                "Ignoring non-array removal list in subscribe_entities event"
            );
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ignored;

impl<'de> Deserialize<'de> for Ignored {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        IgnoredAny::deserialize(deserializer).map(|_| Self)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct EntityDiff {
    #[serde(rename = "+", default)]
    plus: Option<EntityPatch>,
    #[serde(rename = "-", default)]
    minus: Option<RemovedDiff>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
enum RemovedDiff {
    Attrs {
        #[serde(default)]
        a: Vec<Value>,
    },
    List(Vec<Value>),
    Other(Ignored),
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn is_present_attr(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn as_datetime(value: Option<&Value>, fallback: DateTime<Utc>) -> DateTime<Utc> {
    value
        .and_then(Value::as_f64)
        .and_then(datetime_from_unix_secs)
        .unwrap_or(fallback)
}

fn attr_trimmed(attrs: &Map<String, Value>, key: &str) -> String {
    attrs
        .get(key)
        .filter(|val| is_present_attr(val))
        .map_or_else(String::new, |val| json_scalar_to_str(val).trim().to_owned())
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

fn apply_entity_patch(
    entity: &mut EntityState,
    plus: EntityPatch,
    old_state: Option<&str>,
    ts: DateTime<Utc>,
) {
    let valid_s = plus.s.as_ref().filter(|v| !v.is_null());
    let state_patched = valid_s.is_some();
    if let Some(s) = valid_s {
        entity.state = json_scalar_to_str(s).into_owned();
    }
    let attrs_changed = plus.a.as_ref().is_some_and(|pa| !pa.is_empty());
    if let Some(pa) = plus.a {
        entity.attributes.extend(pa);
    }
    match (plus.lc.as_ref(), plus.lu.as_ref()) {
        (Some(lc), Some(lu)) => {
            entity.last_changed = as_datetime(Some(lc), entity.last_changed);
            entity.last_updated = as_datetime(Some(lu), entity.last_changed);
        }
        (Some(lc), None) => {
            if let Some(changed_ts) = lc.as_f64().and_then(datetime_from_unix_secs) {
                entity.last_changed = changed_ts;
                entity.last_updated = changed_ts;
            }
        }
        (None, Some(lu)) => {
            entity.last_updated = as_datetime(Some(lu), entity.last_updated);
        }
        (None, None) => {
            if state_patched && old_state != Some(entity.state.as_str()) {
                entity.last_changed = ts;
                entity.last_updated = ts;
            } else if attrs_changed {
                entity.last_updated = ts;
            }
        }
    }
}

/// Maintains a live mirror of Home Assistant entities from compressed diffs.
#[derive(Debug, Default, Clone)]
pub struct ShadowState {
    entities: BTreeMap<String, EntityState>,
    entity_aliases: HashMap<String, Vec<String>>,
    rules: HouseholdRules,
    hvac_last_active: HashMap<String, (String, DateTime<Utc>)>,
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

    /// Insert or replace an entity snapshot keyed by its `entity_id`.
    pub fn insert_entity(&mut self, entity: EntityState) {
        self.entities.insert(entity.entity_id.clone(), entity);
    }

    #[must_use]
    pub fn entity(&self, entity_id: &str) -> Option<&EntityState> {
        self.entities.get(entity_id)
    }

    #[must_use]
    pub fn entity_mut(&mut self, entity_id: &str) -> Option<&mut EntityState> {
        self.entities.get_mut(entity_id)
    }

    #[must_use]
    pub const fn entities(&self) -> &BTreeMap<String, EntityState> {
        &self.entities
    }

    #[must_use]
    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    #[must_use]
    pub fn alias_count(&self) -> usize {
        self.entity_aliases.len()
    }

    #[must_use]
    pub fn feedback_entity(&self) -> &str {
        &self.rules.feedback_entity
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
    pub fn apply_event(
        &mut self,
        event: EntitiesEvent,
        now: Option<DateTime<Utc>>,
    ) -> Vec<StateChange> {
        let ts = now.unwrap_or_else(Utc::now);
        let mut changes = Vec::new();
        self.apply_added(event.a, ts, &mut changes);
        self.apply_changed(event.c, ts, &mut changes);
        self.apply_removed(&event.r);
        changes
    }

    fn aliases_for(&self, entity_id: &str) -> Vec<String> {
        self.entity_aliases
            .get(entity_id)
            .cloned()
            .unwrap_or_default()
    }

    fn apply_added(
        &mut self,
        added: BTreeMap<String, EntityPatch>,
        ts: DateTime<Utc>,
        changes: &mut Vec<StateChange>,
    ) {
        for (entity_id, raw) in added {
            let lc = as_datetime(raw.lc.as_ref(), ts);
            let lu = as_datetime(raw.lu.as_ref(), lc);
            let state = raw
                .s
                .as_ref()
                .filter(|v| !v.is_null())
                .map_or_else(String::new, |v| json_scalar_to_str(v).into_owned());
            let aliases = self.aliases_for(&entity_id);
            let entity = EntityState {
                entity_id: entity_id.clone(),
                state: state.clone(),
                attributes: raw.a.unwrap_or_default(),
                last_changed: lc,
                last_updated: lu,
                aliases,
            };
            self.entities.insert(entity_id.clone(), entity);
            changes.push(StateChange {
                entity_id,
                old_state: None,
                new_state: state,
                added: true,
                timestamp: lu,
                attribute: None,
            });
        }
    }

    fn apply_changed(
        &mut self,
        diff_entries: BTreeMap<String, EntityDiff>,
        ts: DateTime<Utc>,
        changes: &mut Vec<StateChange>,
    ) {
        for (entity_id, diff) in diff_entries {
            let is_climate = entity_domain(&entity_id) == "climate";
            let (entity, existed, old_state) = match self.entities.entry(entity_id.clone()) {
                Entry::Occupied(entry) => {
                    let entity = entry.into_mut();
                    let old_state = entity.state.clone();
                    (entity, true, Some(old_state))
                }
                Entry::Vacant(entry) => {
                    if diff.plus.is_none() {
                        continue;
                    }
                    let aliases = self
                        .entity_aliases
                        .get(&entity_id)
                        .cloned()
                        .unwrap_or_default();
                    let entity = entry.insert(EntityState {
                        entity_id: entity_id.clone(),
                        state: String::new(),
                        attributes: Map::new(),
                        last_changed: ts,
                        last_updated: ts,
                        aliases,
                    });
                    (entity, false, None)
                }
            };

            let prev_climate = (is_climate && existed).then(|| {
                (
                    attr_trimmed(&entity.attributes, "hvac_action"),
                    attr_trimmed(&entity.attributes, "fan_mode"),
                )
            });

            if let Some(plus) = diff.plus {
                apply_entity_patch(entity, plus, old_state.as_deref(), ts);
            }

            match diff.minus {
                Some(RemovedDiff::Attrs { a } | RemovedDiff::List(a)) => {
                    for key in a {
                        entity.attributes.remove(json_scalar_to_str(&key).as_ref());
                    }
                }
                Some(RemovedDiff::Other(_)) | None => {}
            }

            let new_updated_at = entity.last_updated;
            let state_changed = old_state.as_deref() != Some(entity.state.as_str());
            let new_state = state_changed.then(|| entity.state.clone());
            let next_climate = prev_climate.as_ref().map(|_| {
                (
                    attr_trimmed(&entity.attributes, "hvac_action"),
                    attr_trimmed(&entity.attributes, "fan_mode"),
                )
            });
            if let Some(new_state) = new_state {
                changes.push(StateChange {
                    entity_id: entity_id.clone(),
                    old_state,
                    new_state,
                    added: !existed,
                    timestamp: new_updated_at,
                    attribute: None,
                });
            }
            if let (Some((prev_hvac, prev_fan)), Some((next_hvac, next_fan))) =
                (prev_climate, next_climate)
            {
                self.record_climate_transitions(
                    &entity_id,
                    [
                        ("hvac_action", prev_hvac, next_hvac),
                        ("fan_mode", prev_fan, next_fan),
                    ],
                    new_updated_at,
                    changes,
                );
            }
        }
    }

    fn record_climate_transitions(
        &mut self,
        entity_id: &str,
        transitions: [(&str, String, String); 2],
        new_lu: DateTime<Utc>,
        changes: &mut Vec<StateChange>,
    ) {
        for (attr, old_val, new_val) in transitions {
            if old_val == new_val {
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
                attribute: Some(attr.to_owned()),
            });
        }
    }

    fn apply_removed(&mut self, removed: &[String]) {
        for entity_id in removed {
            self.entities.remove(entity_id);
            self.hvac_last_active.remove(entity_id);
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
    pub fn build_context_summary(&self, now: DateTime<Utc>) -> String {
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

    fn build_climate_parts(&self, now: DateTime<Utc>) -> Vec<String> {
        let mut parts = Vec::new();
        for (eid, e) in &self.entities {
            if e.domain() != "climate" {
                continue;
            }
            let cur = e
                .attributes
                .get("current_temperature")
                .map_or(Cow::Borrowed("none"), json_scalar_to_str);
            let action = attr_trimmed(&e.attributes, "hvac_action");
            let fan_mode = attr_trimmed(&e.attributes, "fan_mode");
            let attr_nn = |k| e.attributes.get(k).filter(|v| !v.is_null());
            let sp = match (
                attr_nn("target_temp_low"),
                attr_nn("target_temp_high"),
                attr_nn("temperature"),
            ) {
                (Some(l), Some(h), _) => {
                    format!("{}-{}", json_scalar_to_str(l), json_scalar_to_str(h))
                }
                (_, _, Some(t)) => json_scalar_to_str(t).into_owned(),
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
                && let Some((prev_act, ended_at)) = self.hvac_last_active.get(eid)
                && let Ok(elapsed) = (now - *ended_at).to_std()
                && elapsed <= Duration::from_mins(5)
            {
                details.push(format!("stopped_{prev_act}={}s_ago", elapsed.as_secs()));
            }
            parts.push(format!(
                "{}={}({})",
                entity_object_id(eid),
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
            && (dom != "sensor" || matches!(dc, "temperature" | "humidity" | "power" | "voltage"))
            && !["_battery", "_current"].iter().any(|s| eid.ends_with(s))
            && (!eid.ends_with("_voltage") || eid.starts_with(DEFAULT_PHASE_VOLTAGE_PREFIX))
        {
            self.unavailable.push(eid);
        }

        match dom {
            "binary_sensor" if st == "on" => {
                if eid.contains("_bypassable") || eid.contains("_fast") {
                    return;
                }
                if matches!(dc, "door" | "window" | "garage_door") || is_fridge_or_freezer_door(eid)
                {
                    self.open_items.push(entity_object_id(eid).to_owned());
                } else if URGENT_DEVICE_CLASSES.contains(&dc) {
                    self.active_alerts
                        .push(format!("{}=on", entity_object_id(eid)));
                }
            }
            "cover"
                if !matches!(st, "closed" | "unavailable" | "unknown")
                    && !non_security_cover_suffixes
                        .iter()
                        .any(|suffix| eid.ends_with(suffix.as_str())) =>
            {
                self.open_items
                    .push(format!("{}({st})", entity_object_id(eid)));
            }
            "lock" if !matches!(st, "locked" | "unavailable" | "unknown") => {
                self.unlocked
                    .push(format!("{}({st})", entity_object_id(eid)));
            }
            "alert" if !matches!(st, "idle" | "off" | "unavailable" | "unknown") => {
                self.active_alerts
                    .push(format!("{}={st}", entity_object_id(eid)));
            }
            "vacuum" if !matches!(st, "docked" | "unavailable" | "unknown") => {
                self.running.push(format!("{}={st}", entity_object_id(eid)));
            }
            "input_boolean" if st == "on" && eid.ends_with("_running") => {
                self.running.push(entity_object_id(eid).to_owned());
            }
            "fan" if st == "on" => self.running.push(entity_object_id(eid).to_owned()),
            "media_player" if matches!(st, "playing" | "on") => {
                self.running.push(format!("{}={st}", entity_object_id(eid)));
            }
            "sensor" => {
                collect_sensor_summary(eid, e, st, dc, &mut self.temps, &mut self.power_readings);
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
        let skipped = DERIVED_TEMP_SUBSTRINGS.iter().any(|sub| eid.contains(sub));
        if !skipped
            && let Ok(val) = st.trim().parse::<f64>()
            && val.is_finite()
        {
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
        && watts.is_finite()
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
    let preview = items
        .iter()
        .take(max_items)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > max_items {
        format!("{preview} (+{} more)", items.len() - max_items)
    } else {
        preview
    }
}
