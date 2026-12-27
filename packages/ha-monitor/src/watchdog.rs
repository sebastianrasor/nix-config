//! Synthetic absence, dwell, and flatline events for the event-driven stream.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use tracing::warn;

use crate::filter::{EventKind, SemanticEvent};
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

/// Emits `dwell_exceeded` and `sensor_flatlined` events from [`ShadowState`].
#[derive(Debug, Clone)]
pub struct SyntheticWatchdog {
    pub door_dwell_seconds: f64,
    pub window_hvac_dwell_seconds: f64,
    pub humidity_threshold: f64,
    pub humidity_dwell_seconds: f64,
    pub vacuum_error_dwell_seconds: f64,
    pub appliance_running_dwell_seconds: f64,
    pub flatline_seconds: f64,
    pub repeat_cooldown_seconds: f64,
    high_humidity_since: HashMap<String, f64>,
    last_emitted: HashMap<(EventKind, String), f64>,
    store: Option<MonitorStore>,
}

impl Default for SyntheticWatchdog {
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
            high_humidity_since: HashMap::new(),
            last_emitted: HashMap::new(),
            store: None,
        }
    }
}

impl SyntheticWatchdog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a SQLite store, restoring persisted dwell/flatline cooldowns across restarts.
    #[must_use]
    pub fn with_store(mut self, store: MonitorStore) -> Self {
        match store.load_watchdog_state() {
            Ok(snapshot) => {
                self.last_emitted = snapshot.last_emitted;
                self.high_humidity_since = snapshot.high_humidity_since;
            }
            Err(err) => warn!("Failed to load persisted watchdog state: {err}"),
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

    pub fn scan(&mut self, shadow: &ShadowState, now: f64) -> Vec<SemanticEvent> {
        let prev_snapshot = self.store.is_some().then(|| self.snapshot());
        let hvac_active = shadow.entities.values().any(|e| {
            e.domain() == "climate"
                && e.attributes
                    .get("hvac_action")
                    .and_then(Value::as_str)
                    .is_some_and(|s| matches!(s, "heating" | "cooling"))
        });

        let mut ctx = ScanCtx {
            now,
            active_keys: HashSet::new(),
            events: Vec::new(),
        };
        let elapsed = |ts: f64| if ts > 0.0 { (now - ts).max(0.0) } else { 0.0 };
        for (eid, entity) in &shadow.entities {
            self.check_dwell(
                eid,
                entity,
                hvac_active,
                elapsed(entity.last_changed),
                &mut ctx,
            );
            self.check_flatline(eid, entity, elapsed(entity.last_updated), &mut ctx);
        }

        // Clear cooldowns for conditions that have resolved so future occurrences fire promptly.
        self.last_emitted
            .retain(|key, _| ctx.active_keys.contains(key));
        if let (Some(store), Some(prev)) = (&self.store, prev_snapshot) {
            let current = self.snapshot();
            if current != prev
                && let Err(err) = store.save_watchdog_state(&current)
            {
                warn!("Failed to persist watchdog state: {err}");
            }
        }
        ctx.events
    }

    fn check_dwell(
        &mut self,
        eid: &str,
        entity: &EntityState,
        hvac_active: bool,
        elapsed_changed: f64,
        ctx: &mut ScanCtx,
    ) {
        let dom = entity.domain();
        let dc = entity.device_class();
        let st = entity.state.as_str();

        if dom == "binary_sensor" && !eid.contains("_bypassable") {
            if (matches!(dc.as_str(), "door" | "garage_door")
                || eid.ends_with("_fridge_door")
                || eid.ends_with("_freezer_door"))
                && st == "on"
                && elapsed_changed >= self.door_dwell_seconds
            {
                let detail = format!("open for {:.0} min", elapsed_changed / 60.0);
                self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, true, ctx);
            } else if dc == "window"
                && st == "on"
                && hvac_active
                && elapsed_changed >= self.window_hvac_dwell_seconds
            {
                let detail = format!(
                    "window open {:.0} min while HVAC active",
                    elapsed_changed / 60.0
                );
                self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, false, ctx);
            }
        } else if dom == "cover"
            && eid == "cover.garage_door"
            && st == "open"
            && elapsed_changed >= self.door_dwell_seconds
        {
            let detail = format!("garage door open for {:.0} min", elapsed_changed / 60.0);
            self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, true, ctx);
        } else if dom == "vacuum"
            && st == "error"
            && elapsed_changed >= self.vacuum_error_dwell_seconds
        {
            let detail = format!("stuck in error for {:.0} min", elapsed_changed / 60.0);
            self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, false, ctx);
        } else if dom == "input_boolean"
            && eid.ends_with("_running")
            && st == "on"
            && elapsed_changed >= self.appliance_running_dwell_seconds
        {
            let detail = format!("running for {:.1} h", elapsed_changed / 3_600.0);
            self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, false, ctx);
        } else if dom == "sensor"
            && dc == "humidity"
            && eid.contains("bathroom")
            && !eid.contains("mold")
        {
            self.check_bathroom_humidity(eid, entity, ctx);
        }
    }

    fn check_bathroom_humidity(&mut self, eid: &str, entity: &EntityState, ctx: &mut ScanCtx) {
        if let Some(val) = entity
            .state
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| *v > self.humidity_threshold)
        {
            let since = *self
                .high_humidity_since
                .entry(eid.to_owned())
                .or_insert(ctx.now);
            if ctx.now - since >= self.humidity_dwell_seconds {
                let detail = format!(
                    "humidity {val:.1}% above {:.0}% for {:.0} min",
                    self.humidity_threshold,
                    (ctx.now - since) / 60.0
                );
                self.emit_synthetic(EventKind::DwellExceeded, eid, entity, detail, false, ctx);
            }
        } else {
            self.high_humidity_since.remove(eid);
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
            && matches!(dc.as_str(), "temperature" | "humidity")
            && !matches!(st, "unavailable" | "unknown")
            && !SKIP_FLATLINE_SUBSTRINGS.iter().any(|sub| eid.contains(sub))
            && elapsed_updated >= self.flatline_seconds
            && st.trim().parse::<f64>().is_ok()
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
        if self.should_emit(key, ctx.now) {
            ctx.events.push(SemanticEvent {
                timestamp: ctx.now,
                entity_id: eid.to_owned(),
                friendly_name: entity.friendly_name(),
                kind,
                old_state: Some(entity.state.clone()),
                new_state: entity.state.clone(),
                detail,
                urgent,
                aliases: entity.aliases.clone(),
            });
        }
    }

    fn should_emit(&mut self, key: (EventKind, String), now: f64) -> bool {
        if let Some(prev) = self.last_emitted.get(&key)
            && now - prev < self.repeat_cooldown_seconds
        {
            return false;
        }
        self.last_emitted.insert(key, now);
        true
    }
}

struct ScanCtx {
    now: f64,
    active_keys: HashSet<(EventKind, String)>,
    events: Vec<SemanticEvent>,
}
