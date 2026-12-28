//! Integration tests for `TelemetryFilter`.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use ha_monitor::filter::{SemanticEvent, TelemetryFilter};
use ha_monitor::state::{EntityState, HouseholdContext, StateChange};
use serde_json::{Map, Value};

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

struct Harness {
    filter: TelemetryFilter,
    ctx: HouseholdContext,
}

impl Harness {
    fn new(person: &str, sleep: &str, alarm: &str) -> Self {
        Self {
            filter: TelemetryFilter::new(),
            ctx: HouseholdContext {
                persons: BTreeMap::from([("person.sebastian".to_owned(), person.to_owned())]),
                sleep_state: sleep.to_owned(),
                alarms: BTreeMap::from([(
                    "alarm_control_panel.alarmo".to_owned(),
                    alarm.to_owned(),
                )]),
                climate_actions: BTreeMap::new(),
            },
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared fixture builder keeping individual tests concise"
    )]
    fn run(
        &mut self,
        eid: &str,
        old: Option<&str>,
        new: &str,
        dc: &str,
        unit: &str,
        attribute: Option<&str>,
        aliases: &[&str],
        known: impl Fn(&str) -> bool,
    ) -> Option<SemanticEvent> {
        let mut attrs =
            Map::from_iter([("friendly_name".to_owned(), Value::String(eid.to_owned()))]);
        if !dc.is_empty() {
            attrs.insert("device_class".to_owned(), Value::String(dc.to_owned()));
        }
        if !unit.is_empty() {
            attrs.insert(
                "unit_of_measurement".to_owned(),
                Value::String(unit.to_owned()),
            );
        }
        let entity = EntityState {
            entity_id: eid.to_owned(),
            state: new.to_owned(),
            attributes: attrs,
            last_changed: ts(100),
            last_updated: ts(100),
            aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        };
        let ch = StateChange {
            entity_id: eid.to_owned(),
            old_state: old.map(str::to_owned),
            new_state: new.to_owned(),
            added: old.is_none(),
            timestamp: ts(100),
            attribute: attribute.map(str::to_owned),
        };
        self.filter.process(&ch, &entity, &self.ctx, known)
    }

    fn seed(&mut self, eid: &str, val: &str, dc: &str, unit: &str, aliases: &[&str]) {
        assert!(
            self.run(eid, None, val, dc, unit, None, aliases, |_| false)
                .is_none()
        );
    }

    fn sensor(
        &mut self,
        eid: &str,
        old: &str,
        new: &str,
        dc: &str,
        unit: &str,
    ) -> Option<SemanticEvent> {
        self.run(eid, Some(old), new, dc, unit, None, &[], |_| false)
    }

    fn sensor_aliased(
        &mut self,
        eid: &str,
        old: &str,
        new: &str,
        aliases: &[&str],
    ) -> Option<SemanticEvent> {
        self.run(eid, Some(old), new, "power", "W", None, aliases, |_| false)
    }

    fn discrete(&mut self, eid: &str, old: &str, new: &str) -> Option<SemanticEvent> {
        self.run(eid, Some(old), new, "", "", None, &[], |_| false)
    }

    fn binary(
        &mut self,
        eid: &str,
        old: &str,
        new: &str,
        dc: &str,
        known: impl Fn(&str) -> bool,
    ) -> Option<SemanticEvent> {
        self.run(eid, Some(old), new, dc, "", None, &[], known)
    }
}

#[test]
fn ignores_config_domains_and_noisy_substrings() {
    let mut h = Harness::new("home", "Awake", "armed_home");
    for eid in [
        "select.kitchen_dimmer_led_mode",
        "light.kitchen_dimmer_light_rgb_indicator",
        "number.living_room_hold_time",
        "button.identify",
        "update.ha_mcp",
        "sensor.kitchen_dimmer_power",
        "sensor.bedroom_1_motion_sensor_battery",
        "sensor.kitchen_microwave_plug_voltage",
        "binary_sensor.living_room_front_door_sensor_bypassable",
        "binary_sensor.bedroom_1_bed_presence_bed_occupied_left_fast",
        "sensor.garage_power_monitor_ct_clamp_12_opposite_phase_power",
    ] {
        assert!(h.discrete(eid, "off", "on").is_none());
    }
    for eid in [
        "sensor.garage_power_monitor_phase_a_frequency",
        "sensor.garage_power_monitor_ct_clamp_a_daily_energy",
        "sensor.bedroom_2_bluetooth_proxy_wi_fi_signal",
        "sensor.bedroom_2_bluetooth_proxy_ip_address",
        "sensor.closet_1_rack_sensor_pressure",
    ] {
        assert!(h.discrete(eid, "on", "unavailable").is_none());
    }
}

#[test]
fn keeps_emporia_phase_voltage_with_deadband() {
    let mut h = Harness::new("home", "Awake", "armed_home");
    let eid = "sensor.garage_power_monitor_phase_a_voltage";
    h.seed(eid, "124.0", "voltage", "V", &[]);
    assert!(h.sensor(eid, "124.0", "125.5", "voltage", "V").is_none());
    assert_eq!(
        h.sensor(eid, "125.5", "120.5", "voltage", "V")
            .unwrap()
            .detail,
        "125.5V -> 120.5V"
    );
}

#[test]
fn power_deadband_and_active_boundary_crossing() {
    let mut h = Harness::new("home", "Awake", "armed_home");
    let eid = "sensor.kitchen_microwave_plug_power";
    h.seed(eid, "0.0", "power", "W", &[]);
    assert!(h.sensor(eid, "0.0", "4.0", "power", "W").is_none());
    assert!(h.sensor(eid, "4.0", "25.0", "power", "W").is_some());
    assert!(h.sensor(eid, "25.0", "60.0", "power", "W").is_none());
    assert!(h.sensor(eid, "60.0", "110.0", "power", "W").is_some());

    let mut ht = Harness::new("home", "Awake", "armed_home");
    let total = "sensor.garage_power_monitor_total_power";
    ht.seed(total, "10.0", "power", "W", &[]);
    assert!(ht.sensor(total, "10.0", "40.0", "power", "W").is_none());
    assert!(ht.sensor(total, "40.0", "220.0", "power", "W").is_some());
    assert!(ht.sensor(total, "220.0", "650.0", "power", "W").is_none());
    assert_eq!(
        ht.sensor(total, "650.0", "750.4", "power", "W")
            .unwrap()
            .detail,
        "650W -> 750W"
    );

    let mut hp = Harness::new("home", "Awake", "armed_home");
    let phase = "sensor.garage_power_monitor_phase_a_power";
    hp.seed(phase, "70.0", "power", "W", &[]);
    assert!(hp.sensor(phase, "70.0", "204.0", "power", "W").is_none());
    assert!(hp.sensor(phase, "204.0", "131.0", "power", "W").is_none());
    assert_eq!(
        hp.sensor(phase, "131.0", "580.0", "power", "W")
            .unwrap()
            .detail,
        "131W -> 580W"
    );

    let ct11 = "sensor.garage_power_monitor_ct_clamp_11_power";
    let aliases = ["Bedroom 2, Bedroom 3 Receptacles Power", "Breaker 33 Power"];
    h.seed(ct11, "7.0", "power", "W", &aliases);
    assert!(h.sensor_aliased(ct11, "7.0", "61.37", &aliases).is_none());
    let ev1 = h.sensor_aliased(ct11, "61.37", "160.2", &aliases).unwrap();
    assert_eq!(ev1.detail, "61W -> 160W");
    assert_eq!(
        ev1.aliases,
        vec!["Bedroom 2, Bedroom 3 Receptacles Power", "Breaker 33 Power"]
    );
    assert_eq!(
        h.sensor_aliased(ct11, "160.2", "7.91", &aliases)
            .unwrap()
            .detail,
        "160W -> 7.9W"
    );

    let fridge = "sensor.bedroom_2_mini_fridge_plug_power";
    h.seed(fridge, "0.0", "power", "W", &[]);
    assert!(h.sensor(fridge, "0.0", "58.1", "power", "W").is_none());
    assert!(h.sensor(fridge, "58.1", "200.0", "power", "W").is_some());
}

#[test]
fn motion_dedup_deadbands_and_hvac_attribute_detail() {
    let known: HashSet<&str> = [
        "binary_sensor.kitchen_motion_sensor_occupancy",
        "binary_sensor.kitchen_motion_sensor_filtered",
        "binary_sensor.bedroom_1_motion_sensor_occupancy",
        "binary_sensor.bedroom_1_motion_sensor_occupancy_filtered",
        "binary_sensor.living_room_motion_sensor_occupancy",
    ]
    .into_iter()
    .collect();
    let is_known = |id: &str| known.contains(id);

    let mut asleep = Harness::new("home", "Asleep", "armed_home");
    let k_occ = "binary_sensor.kitchen_motion_sensor_occupancy";
    let b_occ = "binary_sensor.bedroom_1_motion_sensor_occupancy";
    let lr_occ = "binary_sensor.living_room_motion_sensor_occupancy";
    assert!(
        asleep
            .binary(k_occ, "off", "on", "motion", is_known)
            .is_none()
    );
    assert!(
        asleep
            .binary(b_occ, "off", "on", "motion", is_known)
            .is_none()
    );
    assert!(
        asleep
            .binary(k_occ, "off", "unavailable", "motion", is_known)
            .unwrap()
            .urgent
    );
    assert!(
        !asleep
            .binary(lr_occ, "off", "on", "motion", is_known)
            .unwrap()
            .urgent
    );

    let hvac = asleep
        .run(
            "climate.hallway_2_thermostat",
            Some("idle"),
            "heating",
            "",
            "",
            Some("hvac_action"),
            &[],
            |_| false,
        )
        .unwrap();
    assert_eq!(hvac.detail, "hvac_action: idle -> heating");
    assert!(!hvac.urgent);

    let mut awake = Harness::new("home", "Awake", "armed_home");
    let temp = "sensor.laundry_room_temp_hmd_sensor_temperature";
    awake.seed(temp, "70.0", "temperature", "°F", &[]);
    assert!(
        awake
            .sensor(temp, "70.0", "71.5", "temperature", "°F")
            .is_none()
    );
    assert_eq!(
        awake
            .sensor(temp, "71.5", "72.1", "temperature", "°F")
            .unwrap()
            .detail,
        "71.5°F -> 72.1°F"
    );

    let hum = "sensor.bathroom_1_temp_hmd_sensor_humidity";
    awake.seed(hum, "50.0", "humidity", "%", &[]);
    assert!(awake.sensor(hum, "50.0", "54.0", "humidity", "%").is_none());
    assert!(awake.sensor(hum, "54.0", "55.2", "humidity", "%").is_some());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "sequential urgency assertions across awake, asleep, and away states"
)]
fn fault_transitions_always_pass_and_urgency_rules() {
    let mut awake = Harness::new("home", "Awake", "armed_home");
    let fridge = "sensor.kitchen_fridge_outlet_power_top";
    awake.seed(fridge, "65.0", "power", "W", &[]);
    assert!(
        awake
            .sensor(fridge, "65.0", "unavailable", "power", "W")
            .unwrap()
            .urgent
    );

    for (idx, (person, sleep, alarm)) in [
        ("home", "Asleep", "armed_home"),
        ("not_home", "Awake", "armed_away"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut h = Harness::new(person, sleep, alarm);
        let target = format!("{}.0", 950 + idx * 10);
        assert!(
            !h.sensor(
                "sensor.garage_power_monitor_total_power",
                "400.0",
                &target,
                "power",
                "W"
            )
            .unwrap()
            .urgent
        );
        assert!(
            !h.discrete("switch.bedroom_2_pet_outlet_cat_feeder", "off", "on")
                .unwrap()
                .urgent
        );
        assert!(
            !h.sensor("sensor.kitchen_temp", "70.0", "73.0", "temperature", "°F")
                .unwrap()
                .urgent
        );
        assert!(
            !h.discrete("climate.hallway_2_thermostat", "heat_cool", "heat")
                .unwrap()
                .urgent
        );
        assert!(
            h.discrete("lock.kitchen_back_door_lock", "locked", "unlocked")
                .unwrap()
                .urgent
        );
        assert!(
            h.binary(
                "binary_sensor.kitchen_back_door_sensor",
                "off",
                "on",
                "door",
                |_| false
            )
            .unwrap()
            .urgent
        );
    }

    assert!(
        !awake
            .discrete("cover.bedroom_2_desk", "open", "unavailable")
            .unwrap()
            .urgent
    );
    assert_eq!(
        awake
            .sensor(
                "sensor.bedroom_2_desk_height",
                "49.9",
                "unavailable",
                "",
                "in"
            )
            .unwrap()
            .detail,
        "49.9in -> unavailable"
    );
    assert!(
        !awake
            .discrete("media_player.living_room_tv", "off", "unavailable")
            .unwrap()
            .urgent
    );
    assert!(
        awake
            .discrete("cover.garage_door", "closed", "open")
            .unwrap()
            .urgent
    );

    let mut asleep = Harness::new("home", "Asleep", "armed_home");
    let mut away = Harness::new("not_home", "Awake", "armed_away");
    let m = "binary_sensor.kitchen_motion_sensor_filtered";
    assert!(
        !awake
            .binary(m, "off", "on", "motion", |_| false)
            .unwrap()
            .urgent
    );
    assert!(
        !asleep
            .binary(m, "off", "on", "motion", |_| false)
            .unwrap()
            .urgent
    );
    assert!(
        away.binary(m, "off", "on", "motion", |_| false)
            .unwrap()
            .urgent
    );
}

#[test]
fn rejects_non_finite_floats_and_preserves_discrete_fault_entities() {
    let mut h = Harness::new("home", "Awake", "armed_home");
    let temp = "sensor.kitchen_temp";
    h.seed(temp, "70.0", "temperature", "°F", &[]);
    for bad in ["NaN", "inf", "-inf"] {
        assert!(h.sensor(temp, "70.0", bad, "temperature", "°F").is_none());
    }
    // Baseline was not poisoned by NaN/inf, so normal delta still fires.
    assert!(
        h.sensor(temp, "70.0", "73.0", "temperature", "°F")
            .is_some()
    );

    // Sensor-scoped substrings must not drop discrete fault/alert entities.
    assert!(
        h.discrete("binary_sensor.ups_current_fault", "off", "on")
            .is_some()
    );
    assert!(
        h.discrete("alert.low_voltage_warning", "idle", "on")
            .is_some()
    );
}
