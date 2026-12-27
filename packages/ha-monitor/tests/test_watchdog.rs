//! Integration tests for `SyntheticWatchdog`.

use std::collections::HashSet;

use ha_monitor::filter::EventKind;
use ha_monitor::state::{EntityState, ShadowState};
use ha_monitor::storage::MonitorStore;
use ha_monitor::watchdog::SyntheticWatchdog;
use serde_json::{Map, Value};
use tempfile::tempdir;

fn make_entity(
    entity_id: &str,
    state: &str,
    attrs: &[(&str, &str)],
    last_changed: f64,
    last_updated: f64,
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
#[allow(clippy::too_many_lines)]
fn dwell_and_flatline_detection_and_cooldown() {
    let mut shadow = ShadowState::new();
    let now = 100_000.0;
    shadow.entities.insert(
        "binary_sensor.kitchen_bosch_fridge_fridge_door".to_owned(),
        make_entity(
            "binary_sensor.kitchen_bosch_fridge_fridge_door",
            "on",
            &[("friendly_name", "Fridge Door")],
            now - 700.0,
            now - 700.0,
        ),
    );
    shadow.entities.insert(
        "vacuum.laundry_room_vacuum_robot".to_owned(),
        make_entity(
            "vacuum.laundry_room_vacuum_robot",
            "error",
            &[("friendly_name", "Vacuum Robot")],
            now - 1080.0,
            now - 1080.0,
        ),
    );
    shadow.entities.insert(
        "sensor.bedroom_1_temp_hmd_sensor_temperature".to_owned(),
        make_entity(
            "sensor.bedroom_1_temp_hmd_sensor_temperature",
            "69.0",
            &[
                ("device_class", "temperature"),
                ("unit_of_measurement", "°F"),
            ],
            now - 30_000.0,
            now - 30_000.0,
        ),
    );
    shadow.entities.insert(
        "sensor.hallway_2_temperature_sensor_temperature".to_owned(),
        make_entity(
            "sensor.hallway_2_temperature_sensor_temperature",
            "68.9",
            &[
                ("device_class", "temperature"),
                ("unit_of_measurement", "°F"),
            ],
            now - 30_000.0,
            now - 30_000.0,
        ),
    );
    shadow.entities.insert(
        "sensor.home_dew_point".to_owned(),
        make_entity(
            "sensor.home_dew_point",
            "24.0",
            &[
                ("device_class", "temperature"),
                ("unit_of_measurement", "°F"),
            ],
            now - 40_000.0,
            now - 40_000.0,
        ),
    );
    shadow.entities.insert(
        "sensor.bathroom_1_temp_hmd_sensor_humidity".to_owned(),
        make_entity(
            "sensor.bathroom_1_temp_hmd_sensor_humidity",
            "78.0",
            &[("device_class", "humidity"), ("unit_of_measurement", "%")],
            now,
            now,
        ),
    );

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

    assert_eq!(wd.scan(&shadow, now + 60.0), []);

    let later = wd.scan(&shadow, now + 2800.0);
    let later_kinds: HashSet<(EventKind, &str)> = later
        .iter()
        .map(|e| (e.kind, e.entity_id.as_str()))
        .collect();
    assert_eq!(
        later_kinds,
        HashSet::from([(
            EventKind::DwellExceeded,
            "sensor.bathroom_1_temp_hmd_sensor_humidity"
        )])
    );

    let vac_later = wd.scan(&shadow, now + 10_000.0);
    let vac_kinds: HashSet<(EventKind, &str)> = vac_later
        .iter()
        .map(|e| (e.kind, e.entity_id.as_str()))
        .collect();
    assert_eq!(
        vac_kinds,
        HashSet::from([(EventKind::DwellExceeded, "vacuum.laundry_room_vacuum_robot")])
    );

    shadow
        .entities
        .get_mut("binary_sensor.kitchen_bosch_fridge_fridge_door")
        .unwrap()
        .state = "off".to_owned();
    wd.scan(&shadow, now + 2900.0);
    let door = shadow
        .entities
        .get_mut("binary_sensor.kitchen_bosch_fridge_fridge_door")
        .unwrap();
    door.state = "on".to_owned();
    door.last_changed = now + 2900.0;
    let reopened = wd.scan(&shadow, now + 3600.0);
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
    let now = 50_000.0;
    shadow.entities.insert(
        "climate.hallway_2_thermostat".to_owned(),
        make_entity(
            "climate.hallway_2_thermostat",
            "heat_cool",
            &[("hvac_action", "heating")],
            now - 100.0,
            now - 100.0,
        ),
    );
    shadow.entities.insert(
        "binary_sensor.bedroom_1_window_sensor".to_owned(),
        make_entity(
            "binary_sensor.bedroom_1_window_sensor",
            "on",
            &[
                ("device_class", "window"),
                ("friendly_name", "Window Sensor"),
            ],
            now - 1500.0,
            now - 1500.0,
        ),
    );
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
    let now = 200_000.0;
    shadow.entities.insert(
        "vacuum.laundry_room_vacuum_robot".to_owned(),
        make_entity(
            "vacuum.laundry_room_vacuum_robot",
            "error",
            &[("friendly_name", "Vacuum Robot")],
            now - 12_000.0,
            now - 12_000.0,
        ),
    );
    shadow.entities.insert(
        "sensor.bathroom_1_temp_hmd_sensor_humidity".to_owned(),
        make_entity(
            "sensor.bathroom_1_temp_hmd_sensor_humidity",
            "80.0",
            &[("device_class", "humidity"), ("unit_of_measurement", "%")],
            now,
            now,
        ),
    );

    let store1 = MonitorStore::open(&db_path).unwrap();
    let mut wd1 = SyntheticWatchdog::new().with_store(store1);
    let first = wd1.scan(&shadow, now);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].entity_id, "vacuum.laundry_room_vacuum_robot");

    // Simulate process restart 300s later: vacuum cooldown suppresses re-emission,
    // while bathroom humidity preserves its original start time and fires after dwell.
    let store2 = MonitorStore::open(&db_path).unwrap();
    let mut wd2 = SyntheticWatchdog::new().with_store(store2);
    assert_eq!(wd2.scan(&shadow, now + 300.0), []);

    let after_dwell = wd2.scan(&shadow, now + 2_800.0);
    assert_eq!(after_dwell.len(), 1);
    assert_eq!(
        after_dwell[0].entity_id,
        "sensor.bathroom_1_temp_hmd_sensor_humidity"
    );
}
