//! Integration tests for `ShadowState`.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use ha_monitor::state::{EntitiesEvent, ShadowState};
use serde_json::{Value, json};

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn ev(val: Value) -> EntitiesEvent {
    serde_json::from_value(val).unwrap()
}

#[test]
fn added_changed_removed_and_attr_removal() {
    let mut shadow = ShadowState::new();
    let added = shadow.apply_event(
        ev(json!({
            "a": {
                "person.sebastian": {"s": "home", "a": {"friendly_name": "Sebastian"}, "lc": 100.0},
                "binary_sensor.front_door": {
                    "s": "off",
                    "a": {"device_class": "door", "friendly_name": "Front Door", "extra": 1},
                    "lc": 100.0,
                    "lu": 105.0,
                },
                "sensor.kitchen_temp": {
                    "s": "70.0",
                    "a": {"device_class": "temperature", "unit_of_measurement": "°F"},
                    "lc": 100.0,
                },
            }
        })),
        Some(ts(200)),
    );
    assert_eq!(added.len(), 3);
    assert_eq!(
        shadow
            .entity("binary_sensor.front_door")
            .unwrap()
            .last_updated,
        ts(105)
    );
    assert_eq!(
        shadow.entity("sensor.kitchen_temp").unwrap().last_updated,
        ts(100)
    );

    let changed = shadow.apply_event(
        ev(json!({
            "c": {
                "binary_sensor.front_door": {
                    "+": {"s": "on", "lc": 210.0},
                    "-": {"a": ["extra"]},
                }
            }
        })),
        Some(ts(220)),
    );
    assert_eq!(changed.len(), 1);
    let door = shadow.entity("binary_sensor.front_door").unwrap();
    assert_eq!(door.state, "on");
    assert!(!door.attributes.contains_key("extra"));
    assert_eq!(door.last_changed, ts(210));
    assert_eq!(door.last_updated, ts(210));

    let changed_attr = shadow.apply_event(
        ev(json!({
            "c": {
                "binary_sensor.front_door": {
                    "+": {"a": {"note": "ajar"}, "lu": 230.0},
                    "-": ["note"],
                }
            }
        })),
        Some(ts(230)),
    );
    assert_eq!(changed_attr, []);
    let door = shadow.entity("binary_sensor.front_door").unwrap();
    assert_eq!(door.last_changed, ts(210));
    assert_eq!(door.last_updated, ts(230));
    assert!(!door.attributes.contains_key("note"));

    shadow.apply_event(ev(json!({"r": ["sensor.kitchen_temp"]})), Some(ts(240)));
    assert!(shadow.entity("sensor.kitchen_temp").is_none());
}

#[test]
fn context_summary_includes_key_household_fields() {
    let mut shadow = ShadowState::new();
    shadow.apply_event(
        ev(json!({
            "a": {
                "person.sebastian": {"s": "home", "a": {}, "lc": 1.0},
                "input_select.sleep_state": {"s": "Asleep", "a": {}, "lc": 1.0},
                "alarm_control_panel.alarmo": {"s": "armed_home", "a": {}, "lc": 1.0},
                "climate.hallway_2_thermostat": {
                    "s": "heat_cool",
                    "a": {
                        "friendly_name": "Thermostat",
                        "current_temperature": 69,
                        "target_temp_low": 66,
                        "target_temp_high": 74,
                        "hvac_action": "heating",
                    },
                    "lc": 1.0,
                },
                "binary_sensor.kitchen_back_door_sensor": {
                    "s": "on",
                    "a": {"device_class": "door", "friendly_name": "Back Door Sensor"},
                    "lc": 1.0,
                },
                "sensor.bathroom_1_temp_hmd_sensor_temperature": {
                    "s": "68.1",
                    "a": {
                        "device_class": "temperature",
                        "unit_of_measurement": "°F",
                        "friendly_name": "Temp/Hmd Sensor Temperature",
                    },
                    "lc": 1.0,
                },
                "sensor.bedroom_1_climate_sensor_temperature": {
                    "s": "70.4",
                    "a": {
                        "device_class": "temperature",
                        "unit_of_measurement": "°F",
                        "friendly_name": "Climate Sensor Temperature",
                    },
                    "lc": 1.0,
                },
                "sensor.closet_1_outlet_power_top": {
                    "s": "263.3",
                    "a": {"device_class": "power", "friendly_name": "Outlet Power (top)"},
                    "lc": 1.0,
                },
            }
        })),
        Some(ts(1_700_000_000)),
    );
    let summary = shadow.build_context_summary(ts(1_700_000_000));
    assert!(summary.contains("sleep_state=Asleep"));
    assert!(summary.contains("alarmo=armed_home"));
    assert!(summary.contains("hvac_action=heating"));
    assert!(summary.contains("kitchen_back_door_sensor"));
    assert!(summary.contains("bathroom_1=68.1°F"));
    assert!(summary.contains("bedroom_1=70.4°F"));
    assert!(summary.contains("closet_1_outlet=263W"));
}

#[test]
fn aliases_persist_across_reset_update_live_and_format_top_power() {
    let mut shadow = ShadowState::new();
    let mut aliases = HashMap::new();
    aliases.insert(
        "sensor.garage_power_monitor_ct_clamp_10_power".to_owned(),
        vec![
            "Bedroom 1, Closet 1 Receptacles Power".to_owned(),
            "Breaker 32 Power".to_owned(),
        ],
    );
    aliases.insert(
        "sensor.garage_power_monitor_ct_clamp_5_power".to_owned(),
        vec!["Back Porch, Bedroom 2, Bedroom 3, Bathroom 2, Hallway 2, Kitchen, Living Room Lights Power".to_owned()],
    );
    shadow.set_aliases(aliases);
    shadow.reset();
    shadow.apply_event(
        ev(json!({
            "a": {
                "sensor.garage_power_monitor_ct_clamp_10_power": {
                    "s": "287.4",
                    "a": {"device_class": "power", "friendly_name": "Power Monitor CT Clamp 10 Power"},
                    "lc": 10.0,
                },
                "sensor.garage_power_monitor_ct_clamp_5_power": {
                    "s": "120.0",
                    "a": {"device_class": "power", "friendly_name": "Power Monitor CT Clamp 5 Power"},
                    "lc": 10.0,
                },
                "sensor.closet_1_rack_outlet_power_top": {
                    "s": "263.3",
                    "a": {"device_class": "power", "friendly_name": "Rack Outlet Power (top)"},
                    "lc": 10.0,
                },
            }
        })),
        Some(ts(10)),
    );
    assert_eq!(
        shadow
            .entity("sensor.garage_power_monitor_ct_clamp_10_power")
            .unwrap()
            .aliases,
        vec![
            "Bedroom 1, Closet 1 Receptacles Power".to_owned(),
            "Breaker 32 Power".to_owned(),
        ]
    );
    let summary = shadow.build_context_summary(ts(20));
    assert!(
        summary.contains("garage_power_monitor_ct_clamp_10(Bedroom 1, Closet 1 Receptacles)=287W")
    );
    assert!(summary.contains(
        "garage_power_monitor_ct_clamp_5(Back Porch, Bedroom 2, Bedroom 3, Bathroom 2,...)=120W"
    ));
    assert!(summary.contains("closet_1_rack_outlet=263W"));

    shadow.apply_event(
        ev(json!({
            "c": {
                "sensor.garage_power_monitor_ct_clamp_10_power": {
                    "+": {"s": "301.0"}
                }
            }
        })),
        Some(ts(25)),
    );
    assert_eq!(
        shadow
            .entity("sensor.garage_power_monitor_ct_clamp_10_power")
            .unwrap()
            .aliases,
        vec![
            "Bedroom 1, Closet 1 Receptacles Power".to_owned(),
            "Breaker 32 Power".to_owned(),
        ]
    );

    let mut updated_aliases = HashMap::new();
    updated_aliases.insert(
        "sensor.garage_power_monitor_ct_clamp_10_power".to_owned(),
        vec!["Homelab Rack Power".to_owned()],
    );
    shadow.set_aliases(updated_aliases);
    assert_eq!(
        shadow
            .entity("sensor.garage_power_monitor_ct_clamp_10_power")
            .unwrap()
            .aliases,
        vec!["Homelab Rack Power".to_owned()]
    );
    assert_eq!(
        shadow
            .entity("sensor.garage_power_monitor_ct_clamp_5_power")
            .unwrap()
            .aliases,
        [] as [String; 0]
    );
    let updated_summary = shadow.build_context_summary(ts(30));
    assert!(updated_summary.contains("garage_power_monitor_ct_clamp_10(Homelab Rack)=301W"));
    assert!(updated_summary.contains("garage_power_monitor_ct_clamp_5=120W"));
}

#[test]
fn climate_attribute_transitions_stopped_heating_desk_and_reset() {
    let mut shadow = ShadowState::new();
    shadow.apply_event(
        ev(json!({
            "a": {
                "climate.hallway_2_thermostat": {
                    "s": "heat_cool",
                    "a": {
                        "friendly_name": "Thermostat",
                        "current_temperature": 71,
                        "target_temp_low": 72,
                        "target_temp_high": 75,
                        "hvac_action": "idle",
                        "fan_mode": "off",
                    },
                    "lc": 100.0,
                },
                "cover.bedroom_2_desk": {
                    "s": "open",
                    "a": {"friendly_name": "Standing Desk"},
                    "lc": 100.0,
                },
                "cover.garage_door": {
                    "s": "open",
                    "a": {"friendly_name": "Garage Door"},
                    "lc": 100.0,
                },
            }
        })),
        Some(ts(100)),
    );
    let summary_initial = shadow.build_context_summary(ts(100));
    assert!(!summary_initial.contains("bedroom_2_desk"));
    assert!(summary_initial.contains("garage_door(open)"));

    let changes = shadow.apply_event(
        ev(json!({
            "c": {
                "climate.hallway_2_thermostat": {
                    "+": {"a": {"hvac_action": "heating", "fan_mode": "on"}}
                }
            }
        })),
        Some(ts(150)),
    );
    let attr_map: HashSet<(&str, Option<&str>, &str)> = changes
        .iter()
        .map(|c| {
            (
                c.attribute.as_deref().unwrap_or(""),
                c.old_state.as_deref(),
                c.new_state.as_str(),
            )
        })
        .collect();
    assert!(attr_map.contains(&("hvac_action", Some("idle"), "heating")));
    assert!(attr_map.contains(&("fan_mode", Some("off"), "on")));
    assert_eq!(
        shadow.household_context().climate_actions["climate.hallway_2_thermostat"],
        "heating"
    );
    let summary_heating = shadow.build_context_summary(ts(160));
    assert!(summary_heating.contains("hvac_action=heating"));
    assert!(summary_heating.contains("fan=on"));

    let stop_changes = shadow.apply_event(
        ev(json!({
            "c": {
                "climate.hallway_2_thermostat": {
                    "+": {"a": {"hvac_action": "idle", "fan_mode": "off"}, "lu": 200.0}
                }
            }
        })),
        Some(ts(200)),
    );
    assert_eq!(stop_changes.len(), 2);
    let summary_after_85s = shadow.build_context_summary(ts(285));
    assert!(summary_after_85s.contains("hvac_action=idle, stopped_heating=85s_ago"));
    assert!(!summary_after_85s.contains("fan="));
    let summary_after_301s = shadow.build_context_summary(ts(501));
    assert!(!summary_after_301s.contains("stopped_heating"));

    shadow.reset();
    assert!(shadow.entities().is_empty());
    assert!(
        !shadow
            .build_context_summary(ts(285))
            .contains("stopped_heating")
    );
}

#[test]
fn handles_null_state_invalid_lc_phantom_diff_non_finite_and_cap_suffix() {
    let mut shadow = ShadowState::new();
    let changes = shadow.apply_event(
        ev(json!({
            "a": {
                "sensor.null_state": {"s": null, "lc": 100.0},
                "sensor.garage_power_monitor_phase_a_voltage": {
                    "s": "unavailable",
                    "a": {"device_class": "voltage"},
                    "lc": 100.0,
                },
                "sensor.bad_temp": {"s": "NaN", "a": {"device_class": "temperature"}, "lc": 100.0},
                "sensor.bad_power": {"s": "inf", "a": {"device_class": "power"}, "lc": 100.0},
            },
            "c": {
                "sensor.phantom": {"-": {"a": ["foo"]}},
            }
        })),
        Some(ts(200)),
    );
    assert_eq!(shadow.entity("sensor.null_state").unwrap().state, "");
    assert!(shadow.entity("sensor.phantom").is_none());
    assert!(!changes.iter().any(|c| c.entity_id == "sensor.phantom"));

    // Invalid lc with lu omitted preserves previous last_changed.
    shadow.apply_event(
        ev(json!({"c": {"sensor.null_state": {"+": {"s": "ok", "lc": "bad"}}}})),
        Some(ts(300)),
    );
    assert_eq!(
        shadow.entity("sensor.null_state").unwrap().last_changed,
        ts(100)
    );

    // >12 open items show "(+N more)" suffix; phase voltage unavailable appears; NaN/inf omitted.
    for idx in 0..14 {
        shadow.apply_event(
            ev(json!({
                "a": {
                    format!("binary_sensor.door_{idx}"): {
                        "s": "on",
                        "a": {"device_class": "door"},
                        "lc": 100.0,
                    }
                }
            })),
            Some(ts(300)),
        );
    }
    let summary = shadow.build_context_summary(ts(300));
    assert!(summary.contains("(+2 more)"));
    assert!(summary.contains("sensor.garage_power_monitor_phase_a_voltage"));
    assert!(!summary.contains("NaN"));
    assert!(!summary.contains("inf"));
}
