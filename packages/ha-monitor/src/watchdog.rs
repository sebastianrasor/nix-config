//! Synthetic absence, dwell, and flatline events for the event-driven stream.

use std::collections::{HashMap, HashSet};

use aho_corasick::AhoCorasick;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tracing::warn;

use crate::filter::{EventKind, SemanticEvent};
use crate::rules::WatchdogRules;
use crate::state::{EntityState, ShadowState};
use crate::storage::{MonitorStore, WatchdogSnapshot};

pub const SKIP_FLATLINE_SUBSTRINGS: &[&str] = &[
    "_battery",
    "dew_point",
    "heat_index",
    "wind_chill",
    "apparent_temperature",
    "hallway_2_temperature_sensor",
    "nest_temperature_sensor",
];

fn build_skip_matcher(patterns: &[String]) -> AhoCorasick {
    let non_empty: Vec<&str> = patterns
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    AhoCorasick::new(non_empty).expect("valid literal substring matcher")
}

/// Emits `dwell_exceeded` and `sensor_flatlined` events from [`ShadowState`].
#[derive(Debug, Clone)]
pub struct SyntheticWatchdog {
    rules: WatchdogRules,
    skip_flatline_matcher: AhoCorasick,
    high_humidity_since: HashMap<String, DateTime<Utc>>,
    last_emitted: HashMap<(EventKind, String), DateTime<Utc>>,
    store: Option<MonitorStore>,
}

impl Default for SyntheticWatchdog {
    fn default() -> Self {
        Self::with_rules(WatchdogRules::default())
    }
}

impl SyntheticWatchdog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_rules(rules: WatchdogRules) -> Self {
        let skip_flatline_matcher = build_skip_matcher(&rules.skip_flatline_substrings);
        Self {
            rules,
            skip_flatline_matcher,
            high_humidity_since: HashMap::new(),
            last_emitted: HashMap::new(),
            store: None,
        }
    }

    /// Hot-swap watchdog rules while preserving active cooldowns and humidity timers.
    pub fn apply_rules(&mut self, rules: WatchdogRules) {
        self.skip_flatline_matcher = build_skip_matcher(&rules.skip_flatline_substrings);
        self.rules = rules;
    }

    /// Attach a SQLite store, restoring persisted dwell/flatline cooldowns across restarts.
    #[must_use]
    pub fn with_store(mut self, store: MonitorStore) -> Self {
        match store.load_watchdog_state() {
            Ok(snapshot) => {
                self.last_emitted = snapshot.last_emitted;
                self.high_humidity_since = snapshot.high_humidity_since;
            }
            Err(err) => warn!(error = %err, "Failed to load persisted watchdog state"),
        }
        self.store = Some(store);
        self
    }

    #[must_use]
    pub fn snapshot(&self) -> WatchdogSnapshot {
        WatchdogSnapshot {
            last_emitted: self.last_emitted.clone(),
            high_humidity_since: self.high_humidity_since.clone(),
        }
    }

    #[must_use]
    pub fn active_cooldown_count(&self) -> usize {
        self.last_emitted.len()
    }

    /// Return `true` if a SQLite store is attached for persistence.
    #[must_use]
    pub const fn has_store(&self) -> bool {
        self.store.is_some()
    }

    /// Replace the persisted store attachment without reloading state (used by async actors
    /// that persist snapshots off-thread).
    pub fn detach_store(&mut self) {
        self.store = None;
    }

    pub fn scan(&mut self, shadow: &ShadowState, now: DateTime<Utc>) -> Vec<SemanticEvent> {
        let prev_snapshot = self.store.is_some().then(|| self.snapshot());
        let hvac_active = shadow.entities().values().any(|e| {
            e.domain() == "climate"
                && e.attributes
                    .get("hvac_action")
                    .and_then(Value::as_str)
                    .is_some_and(|s| matches!(s, "heating" | "cooling"))
        });

        let mut ctx = ScanCtx {
            now,
            active_keys: HashSet::new(),
            open_windows: HashSet::new(),
            seen_humidity_entities: HashSet::new(),
            events: Vec::new(),
        };
        let elapsed = |ts: DateTime<Utc>| {
            if ts > DateTime::UNIX_EPOCH {
                (now - ts).as_seconds_f64().max(0.0)
            } else {
                0.0
            }
        };
        for (eid, entity) in shadow.entities() {
            if entity.domain() == "binary_sensor"
                && !eid.contains("_bypassable")
                && entity.device_class() == "window"
                && entity.state == "on"
            {
                ctx.open_windows.insert(eid.clone());
            }
            self.check_dwell(
                eid,
                entity,
                hvac_active,
                elapsed(entity.last_changed),
                &mut ctx,
            );
            self.check_flatline(eid, entity, elapsed(entity.last_updated), &mut ctx);
        }

        // Clear cooldowns once conditions resolve, but keep window-HVAC cooldowns while the window
        // remains open so HVAC short-cycling does not trigger repeat alerts.
        self.last_emitted.retain(|key, _| {
            ctx.active_keys.contains(key)
                || (key.0 == EventKind::DwellExceeded && ctx.open_windows.contains(&key.1))
        });
        // Prune humidity dwell trackers for entities removed or reclassified from ShadowState.
        self.high_humidity_since
            .retain(|eid, _| ctx.seen_humidity_entities.contains(eid));
        if let (Some(store), Some(prev)) = (&self.store, prev_snapshot) {
            let current = self.snapshot();
            if current != prev
                && let Err(err) = store.save_watchdog_state(&current)
            {
                warn!(error = %err, "Failed to persist watchdog state");
            }
        }
        ctx.events
    }

    fn dwell_detail(
        &mut self,
        eid: &str,
        entity: &EntityState,
        hvac_active: bool,
        elapsed_changed: f64,
        ctx: &mut ScanCtx,
    ) -> Option<(String, bool)> {
        let now = ctx.now;
        let (dom, dc, st) = (
            entity.domain(),
            entity.device_class(),
            entity.state.as_str(),
        );
        let r = &self.rules;
        if dom == "binary_sensor" && !eid.contains("_bypassable") && st == "on" {
            let is_door =
                matches!(dc, "door" | "garage_door") || crate::is_fridge_or_freezer_door(eid);
            if is_door && elapsed_changed >= r.door_dwell_seconds {
                return Some((format!("open for {:.0} min", elapsed_changed / 60.0), true));
            }
            if dc == "window" && hvac_active && elapsed_changed >= r.window_hvac_dwell_seconds {
                return Some((
                    format!(
                        "window open {:.0} min while HVAC active",
                        elapsed_changed / 60.0
                    ),
                    false,
                ));
            }
        } else if dom == "cover"
            && r.garage_cover_entities.iter().any(|c| c == eid)
            && st == "open"
            && elapsed_changed >= r.door_dwell_seconds
        {
            return Some((
                format!("garage door open for {:.0} min", elapsed_changed / 60.0),
                true,
            ));
        } else if dom == "vacuum"
            && st == "error"
            && elapsed_changed >= r.vacuum_error_dwell_seconds
        {
            return Some((
                format!("stuck in error for {:.0} min", elapsed_changed / 60.0),
                false,
            ));
        } else if dom == "input_boolean"
            && eid.ends_with("_running")
            && st == "on"
            && elapsed_changed >= r.appliance_running_dwell_seconds
        {
            return Some((
                format!("running for {:.1} h", elapsed_changed / 3_600.0),
                false,
            ));
        } else if dom == "sensor"
            && dc == "humidity"
            && eid.contains("bathroom")
            && !eid.contains("mold")
        {
            ctx.seen_humidity_entities.insert(eid.to_owned());
            if let Some(val) = st
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > r.humidity_threshold)
            {
                let since = *self
                    .high_humidity_since
                    .entry(eid.to_owned())
                    .or_insert(now);
                let held_secs = (now - since).as_seconds_f64();
                if held_secs >= r.humidity_dwell_seconds {
                    return Some((
                        format!(
                            "humidity {val:.1}% above {:.0}% for {:.0} min",
                            r.humidity_threshold,
                            held_secs / 60.0
                        ),
                        false,
                    ));
                }
            } else {
                self.high_humidity_since.remove(eid);
            }
        }
        None
    }

    fn check_dwell(
        &mut self,
        eid: &str,
        entity: &EntityState,
        hvac_active: bool,
        elapsed_changed: f64,
        ctx: &mut ScanCtx,
    ) {
        if let Some((detail, urgent)) =
            self.dwell_detail(eid, entity, hvac_active, elapsed_changed, ctx)
        {
            self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, urgent, ctx);
        }
    }

    fn check_flatline(
        &mut self,
        eid: &str,
        entity: &EntityState,
        elapsed_updated: f64,
        ctx: &mut ScanCtx,
    ) {
        let dc = entity.device_class();
        let st = entity.state.as_str();
        if entity.domain() == "sensor"
            && matches!(dc, "temperature" | "humidity")
            && !matches!(st, "unavailable" | "unknown")
            && !self.skip_flatline_matcher.is_match(eid)
            && elapsed_updated >= self.rules.flatline_seconds
            && st.trim().parse::<f64>().is_ok_and(f64::is_finite)
        {
            let detail = format!(
                "unchanged at {st}{} for {:.1} h",
                entity.unit(),
                elapsed_updated / 3_600.0
            );
            self.emit_synthetic(EventKind::SensorFlatlined, eid, entity, detail, false, ctx);
        }
    }

    fn emit_synthetic(
        &mut self,
        kind: EventKind,
        eid: &str,
        entity: &EntityState,
        detail: String,
        urgent: bool,
        ctx: &mut ScanCtx,
    ) {
        let key = (kind, eid.to_owned());
        ctx.active_keys.insert(key.clone());
        if self.should_emit(key, urgent, ctx.now) {
            ctx.events.push(SemanticEvent {
                timestamp: ctx.now,
                entity_id: eid.to_owned(),
                friendly_name: entity.friendly_name().into_owned(),
                kind,
                old_state: Some(entity.state.clone()),
                new_state: entity.state.clone(),
                detail,
                urgent,
                aliases: entity.aliases.clone(),
            });
        }
    }

    fn should_emit(&mut self, key: (EventKind, String), urgent: bool, now: DateTime<Utc>) -> bool {
        let cooldown = if urgent {
            self.rules.urgent_repeat_cooldown_seconds
        } else {
            self.rules.repeat_cooldown_seconds
        };
        if let Some(prev) = self.last_emitted.get(&key)
            && (now - *prev).as_seconds_f64() < cooldown
        {
            return false;
        }
        self.last_emitted.insert(key, now);
        true
    }
}

struct ScanCtx {
    now: DateTime<Utc>,
    active_keys: HashSet<(EventKind, String)>,
    open_windows: HashSet<String>,
    seen_humidity_entities: HashSet<String>,
    events: Vec<SemanticEvent>,
}
