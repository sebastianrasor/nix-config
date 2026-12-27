//! Integration tests for `ShadowState`.

use std::collections::{HashMap, HashSet};

use ha_monitor::state::ShadowState;
use serde_json::json;

#[test]
fn added_changed_removed_and_attr_removal() {
    let mut shadow = ShadowState::new();
    let added = shadow.apply_event(
        &json!({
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
        }),
        Some(200.0),
    );
    assert_eq!(added.len(), 3);
    assert_eq!(
        shadow.entities["binary_sensor.front_door"].last_updated,
        105.0
    );
    assert_eq!(shadow.entities["sensor.kitchen_temp"].last_updated, 100.0);

    let changed = shadow.apply_event(
        &json!({
            "c": {
                "binary_sensor.front_door": {
                    "+": {"s": "on", "lc": 210.0},
                    "-": {"a": ["extra"]},
                }
            }
        }),
        Some(220.0),
    );
    assert_eq!(changed.len(), 1);
    let door = &shadow.entities["binary_sensor.front_door"];
    assert_eq!(door.state, "on");
    assert!(!door.attributes.contains_key("extra"));
    assert_eq!(door.last_changed, 210.0);
    assert_eq!(door.last_updated, 210.0);

    let changed_attr = shadow.apply_event(
        &json!({
            "c": {
                "binary_sensor.front_door": {
                    "+": {"a": {"note": "ajar"}, "lu": 230.0},
                    "-": ["note"],
                }
            }
        }),
        Some(230.0),
    );
    assert_eq!(changed_attr, []);
    let door = &shadow.entities["binary_sensor.front_door"];
    assert_eq!(door.last_changed, 210.0);
    assert_eq!(door.last_updated, 230.0);
    assert!(!door.attributes.contains_key("note"));

    shadow.apply_event(&json!({"r": ["sensor.kitchen_temp"]}), Some(240.0));
    assert!(!shadow.entities.contains_key("sensor.kitchen_temp"));
}

#[test]
fn context_summary_includes_key_household_fields() {
    let mut shadow = ShadowState::new();
    shadow.apply_event(
        &json!({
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
        }),
        Some(1_700_000_000.0),
    );
    let summary = shadow.build_context_summary(1_700_000_000.0);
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
        &json!({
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
        }),
        Some(10.0),
    );
    assert_eq!(
        shadow.entities["sensor.garage_power_monitor_ct_clamp_10_power"].aliases,
        vec![
            "Bedroom 1, Closet 1 Receptacles Power".to_owned(),
            "Breaker 32 Power".to_owned(),
        ]
    );
    let summary = shadow.build_context_summary(20.0);
    assert!(
        summary.contains("garage_power_monitor_ct_clamp_10(Bedroom 1, Closet 1 Receptacles)=287W")
    );
    assert!(summary.contains(
        "garage_power_monitor_ct_clamp_5(Back Porch, Bedroom 2, Bedroom 3, Bathroom 2,...)=120W"
    ));
    assert!(summary.contains("closet_1_rack_outlet=263W"));

    shadow.apply_event(
        &json!({
            "c": {
                "sensor.garage_power_monitor_ct_clamp_10_power": {
                    "+": {"s": "301.0"}
                }
            }
        }),
        Some(25.0),
    );
    assert_eq!(
        shadow.entities["sensor.garage_power_monitor_ct_clamp_10_power"].aliases,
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
        shadow.entities["sensor.garage_power_monitor_ct_clamp_10_power"].aliases,
        vec!["Homelab Rack Power".to_owned()]
    );
    assert_eq!(
        shadow.entities["sensor.garage_power_monitor_ct_clamp_5_power"].aliases,
        [] as [String; 0]
    );
    let updated_summary = shadow.build_context_summary(30.0);
    assert!(updated_summary.contains("garage_power_monitor_ct_clamp_10(Homelab Rack)=301W"));
    assert!(updated_summary.contains("garage_power_monitor_ct_clamp_5=120W"));
}

#[test]
fn climate_attribute_transitions_stopped_heating_desk_and_reset() {
    let mut shadow = ShadowState::new();
    shadow.apply_event(
        &json!({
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
        }),
        Some(100.0),
    );
    let summary_initial = shadow.build_context_summary(100.0);
    assert!(!summary_initial.contains("bedroom_2_desk"));
    assert!(summary_initial.contains("garage_door(open)"));

    let changes = shadow.apply_event(
        &json!({
            "c": {
                "climate.hallway_2_thermostat": {
                    "+": {"a": {"hvac_action": "heating", "fan_mode": "on"}}
                }
            }
        }),
        Some(150.0),
    );
    let attr_map: HashSet<(&str, Option<&str>, &str)> = changes
        .iter()
        .map(|c| {
            (
                c.attribute.as_str(),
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
    let summary_heating = shadow.build_context_summary(160.0);
    assert!(summary_heating.contains("hvac_action=heating"));
    assert!(summary_heating.contains("fan=on"));

    let stop_changes = shadow.apply_event(
        &json!({
            "c": {
                "climate.hallway_2_thermostat": {
                    "+": {"a": {"hvac_action": "idle", "fan_mode": "off"}, "lu": 200.0}
                }
            }
        }),
        Some(200.0),
    );
    assert_eq!(stop_changes.len(), 2);
    let summary_after_85s = shadow.build_context_summary(285.0);
    assert!(summary_after_85s.contains("hvac_action=idle, stopped_heating=85s_ago"));
    assert!(!summary_after_85s.contains("fan="));
    let summary_after_301s = shadow.build_context_summary(501.0);
    assert!(!summary_after_301s.contains("stopped_heating"));

    shadow.reset();
    assert!(shadow.entities.is_empty());
    assert!(
        !shadow
            .build_context_summary(285.0)
            .contains("stopped_heating")
    );
}
