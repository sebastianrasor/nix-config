//! Integration tests for `SyntheticWatchdog`.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::filter::EventKind;
use ha_monitor::state::{EntityState, ShadowState};
use ha_monitor::storage::MonitorStore;
use ha_monitor::watchdog::SyntheticWatchdog;
use serde_json::{Map, Value};
use tempfile::tempdir;

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn make_entity(
    entity_id: &str,
    state: &str,
    attrs: &[(&str, &str)],
    last_changed: DateTime<Utc>,
    last_updated: DateTime<Utc>,
) -> EntityState {
    let mut map = Map::new();
    for (k, v) in attrs {
        map.insert((*k).to_owned(), Value::String((*v).to_owned()));
    }
    EntityState {
        entity_id: entity_id.to_owned(),
        state: state.to_owned(),
        attributes: map,
        last_changed,
        last_updated,
        aliases: vec![],
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end dwell, flatline, and cooldown lifecycle test"
)]
fn dwell_and_flatline_detection_and_cooldown() {
    let mut shadow = ShadowState::new();
    let now = ts(100_000);
    shadow.insert_entity(make_entity(
        "binary_sensor.kitchen_bosch_fridge_fridge_door",
        "on",
        &[("friendly_name", "Fridge Door")],
        now - Duration::from_secs(700),
        now - Duration::from_secs(700),
    ));
    shadow.insert_entity(make_entity(
        "vacuum.laundry_room_vacuum_robot",
        "error",
        &[("friendly_name", "Vacuum Robot")],
        now - Duration::from_mins(18),
        now - Duration::from_mins(18),
    ));
    shadow.insert_entity(make_entity(
        "sensor.bedroom_1_temp_hmd_sensor_temperature",
        "69.0",
        &[
            ("device_class", "temperature"),
            ("unit_of_measurement", "°F"),
        ],
        now - Duration::from_mins(500),
        now - Duration::from_mins(500),
    ));
    shadow.insert_entity(make_entity(
        "sensor.hallway_2_temperature_sensor_temperature",
        "68.9",
        &[
            ("device_class", "temperature"),
            ("unit_of_measurement", "°F"),
        ],
        now - Duration::from_mins(500),
        now - Duration::from_mins(500),
    ));
    shadow.insert_entity(make_entity(
        "sensor.home_dew_point",
        "24.0",
        &[
            ("device_class", "temperature"),
            ("unit_of_measurement", "°F"),
        ],
        now - Duration::from_secs(40_000),
        now - Duration::from_secs(40_000),
    ));
    shadow.insert_entity(make_entity(
        "sensor.bathroom_1_temp_hmd_sensor_humidity",
        "78.0",
        &[("device_class", "humidity"), ("unit_of_measurement", "%")],
        now,
        now,
    ));

    let mut wd = SyntheticWatchdog::new();
    let first = wd.scan(&shadow, now);
    let kinds: HashSet<(EventKind, &str)> = first
        .iter()
        .map(|e| (e.kind, e.entity_id.as_str()))
        .collect();
    assert!(kinds.contains(&(
        EventKind::DwellExceeded,
        "binary_sensor.kitchen_bosch_fridge_fridge_door"
    )));
    assert!(!kinds.contains(&(EventKind::DwellExceeded, "vacuum.laundry_room_vacuum_robot")));
    assert!(kinds.contains(&(
        EventKind::SensorFlatlined,
        "sensor.bedroom_1_temp_hmd_sensor_temperature"
    )));
    assert!(!kinds.contains(&(
        EventKind::SensorFlatlined,
        "sensor.hallway_2_temperature_sensor_temperature"
    )));
    assert!(!kinds.contains(&(EventKind::SensorFlatlined, "sensor.home_dew_point")));
    assert!(!kinds.contains(&(
        EventKind::DwellExceeded,
        "sensor.bathroom_1_temp_hmd_sensor_humidity"
    )));

    assert_eq!(wd.scan(&shadow, now + Duration::from_secs(60)), []);

    // At +2800s: bathroom humidity crosses 45-min dwell, AND the urgent fridge door passes its
    // 30-min urgent repeat cooldown (while non-urgent flatlined temperature remains suppressed).
    let later = wd.scan(&shadow, now + Duration::from_secs(2800));
    let later_kinds: HashSet<(EventKind, &str)> = later
        .iter()
        .map(|e| (e.kind, e.entity_id.as_str()))
        .collect();
    assert_eq!(
        later_kinds,
        HashSet::from([
            (
                EventKind::DwellExceeded,
                "sensor.bathroom_1_temp_hmd_sensor_humidity"
            ),
            (
                EventKind::DwellExceeded,
                "binary_sensor.kitchen_bosch_fridge_fridge_door"
            ),
        ])
    );

    let vac_later = wd.scan(&shadow, now + Duration::from_secs(10_000));
    let vac_kinds: HashSet<(EventKind, &str)> = vac_later
        .iter()
        .map(|e| (e.kind, e.entity_id.as_str()))
        .collect();
    assert_eq!(
        vac_kinds,
        HashSet::from([
            (EventKind::DwellExceeded, "vacuum.laundry_room_vacuum_robot"),
            (
                EventKind::DwellExceeded,
                "binary_sensor.kitchen_bosch_fridge_fridge_door"
            ),
        ])
    );

    shadow
        .entity_mut("binary_sensor.kitchen_bosch_fridge_fridge_door")
        .unwrap()
        .state = "off".to_owned();
    wd.scan(&shadow, now + Duration::from_secs(2900));
    let door = shadow
        .entity_mut("binary_sensor.kitchen_bosch_fridge_fridge_door")
        .unwrap();
    door.state = "on".to_owned();
    door.last_changed = now + Duration::from_secs(2900);
    let reopened = wd.scan(&shadow, now + Duration::from_secs(3600));
    let reopened_pairs: Vec<(EventKind, &str)> = reopened
        .iter()
        .map(|e| (e.kind, e.entity_id.as_str()))
        .collect();
    assert_eq!(
        reopened_pairs,
        vec![(
            EventKind::DwellExceeded,
            "binary_sensor.kitchen_bosch_fridge_fridge_door"
        )]
    );
}

#[test]
fn window_open_while_hvac_active() {
    let mut shadow = ShadowState::new();
    let now = ts(50_000);
    shadow.insert_entity(make_entity(
        "climate.hallway_2_thermostat",
        "heat_cool",
        &[("hvac_action", "heating")],
        now - Duration::from_secs(100),
        now - Duration::from_secs(100),
    ));
    shadow.insert_entity(make_entity(
        "binary_sensor.bedroom_1_window_sensor",
        "on",
        &[
            ("device_class", "window"),
            ("friendly_name", "Window Sensor"),
        ],
        now - Duration::from_mins(25),
        now - Duration::from_mins(25),
    ));
    let mut wd = SyntheticWatchdog::new();
    let events = wd.scan(&shadow, now);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::DwellExceeded);
    assert_eq!(events[0].entity_id, "binary_sensor.bedroom_1_window_sensor");
}

#[test]
fn watchdog_cooldowns_and_humidity_dwell_survive_restarts() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("ha-monitor.db");

    let mut shadow = ShadowState::new();
    let now = ts(200_000);
    shadow.insert_entity(make_entity(
        "vacuum.laundry_room_vacuum_robot",
        "error",
        &[("friendly_name", "Vacuum Robot")],
        now - Duration::from_mins(200),
        now - Duration::from_mins(200),
    ));
    shadow.insert_entity(make_entity(
        "sensor.bathroom_1_temp_hmd_sensor_humidity",
        "80.0",
        &[("device_class", "humidity"), ("unit_of_measurement", "%")],
        now,
        now,
    ));

    let store1 = MonitorStore::open(&db_path).unwrap();
    let mut wd1 = SyntheticWatchdog::new().with_store(store1);
    let first = wd1.scan(&shadow, now);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].entity_id, "vacuum.laundry_room_vacuum_robot");

    // Simulate process restart 300s later: vacuum cooldown suppresses re-emission,
    // while bathroom humidity preserves its original start time and fires after dwell.
    let store2 = MonitorStore::open(&db_path).unwrap();
    let mut wd2 = SyntheticWatchdog::new().with_store(store2);
    assert_eq!(wd2.scan(&shadow, now + Duration::from_secs(300)), []);

    let after_dwell = wd2.scan(&shadow, now + Duration::from_secs(2_800));
    assert_eq!(after_dwell.len(), 1);
    assert_eq!(
        after_dwell[0].entity_id,
        "sensor.bathroom_1_temp_hmd_sensor_humidity"
    );
}

#[test]
fn rejects_non_finite_states_preserves_window_cooldown_and_prunes_removed_humidity() {
    let mut shadow = ShadowState::new();
    let now = ts(300_000);
    shadow.insert_entity(make_entity(
        "sensor.bathroom_1_humidity",
        "inf",
        &[("device_class", "humidity"), ("unit_of_measurement", "%")],
        now - Duration::from_secs(40_000),
        now - Duration::from_secs(40_000),
    ));
    shadow.insert_entity(make_entity(
        "sensor.room_temp",
        "NaN",
        &[
            ("device_class", "temperature"),
            ("unit_of_measurement", "°F"),
        ],
        now - Duration::from_secs(40_000),
        now - Duration::from_secs(40_000),
    ));
    let mut wd = SyntheticWatchdog::new();
    assert_eq!(wd.scan(&shadow, now), []);

    // Track a finite high-humidity sensor, then remove it and verify pruning.
    shadow.insert_entity(make_entity(
        "sensor.bathroom_2_humidity",
        "82.0",
        &[("device_class", "humidity"), ("unit_of_measurement", "%")],
        now,
        now,
    ));
    wd.scan(&shadow, now);
    assert_eq!(wd.snapshot().high_humidity_since.len(), 1);
    shadow.apply_event(
        serde_json::from_value(serde_json::json!({"r": ["sensor.bathroom_2_humidity"]})).unwrap(),
        Some(now + Duration::from_secs(60)),
    );
    wd.scan(&shadow, now + Duration::from_secs(60));
    assert!(wd.snapshot().high_humidity_since.is_empty());

    // Window-open cooldown survives HVAC heating -> idle -> heating short-cycling.
    shadow.insert_entity(make_entity(
        "climate.main",
        "heat_cool",
        &[("hvac_action", "heating")],
        now,
        now,
    ));
    shadow.insert_entity(make_entity(
        "binary_sensor.bedroom_window",
        "on",
        &[("device_class", "window")],
        now - Duration::from_mins(25),
        now - Duration::from_mins(25),
    ));
    assert_eq!(wd.scan(&shadow, now + Duration::from_secs(120)).len(), 1);
    shadow
        .entity_mut("climate.main")
        .unwrap()
        .attributes
        .insert("hvac_action".to_owned(), Value::String("idle".to_owned()));
    assert_eq!(wd.scan(&shadow, now + Duration::from_secs(180)), []);
    shadow
        .entity_mut("climate.main")
        .unwrap()
        .attributes
        .insert(
            "hvac_action".to_owned(),
            Value::String("heating".to_owned()),
        );
    assert_eq!(wd.scan(&shadow, now + Duration::from_secs(240)), []);
    // Closing the window clears the cooldown so reopening fires after dwell.
    let win = shadow.entity_mut("binary_sensor.bedroom_window").unwrap();
    win.state = "off".to_owned();
    wd.scan(&shadow, now + Duration::from_secs(300));
    assert_eq!(wd.active_cooldown_count(), 0);
}
