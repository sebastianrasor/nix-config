//! Integration tests for `TelemetryFilter`.

use std::collections::{BTreeMap, HashSet};

use ha_monitor::filter::{SemanticEvent, TelemetryFilter};
use ha_monitor::state::{EntityState, HouseholdContext, StateChange};
use serde_json::{Map, Value};

struct FilterHarness(TelemetryFilter);

impl FilterHarness {
    fn new() -> Self {
        Self(TelemetryFilter::new())
    }

    fn process(
        &mut self,
        pair: &(StateChange, EntityState),
        household_ctx: &HouseholdContext,
        known: impl Fn(&str) -> bool,
    ) -> Option<SemanticEvent> {
        self.0.process(&pair.0, &pair.1, household_ctx, known)
    }
}

#[allow(clippy::too_many_arguments)]
fn change(
    entity_id: &str,
    old_state: Option<&str>,
    new_state: &str,
    device_class: &str,
    unit: &str,
    added: bool,
    attribute: &str,
    aliases: &[&str],
) -> (StateChange, EntityState) {
    let mut attrs = Map::new();
    attrs.insert(
        "friendly_name".to_owned(),
        Value::String(entity_id.to_owned()),
    );
    if !device_class.is_empty() {
        attrs.insert(
            "device_class".to_owned(),
            Value::String(device_class.to_owned()),
        );
    }
    if !unit.is_empty() {
        attrs.insert(
            "unit_of_measurement".to_owned(),
            Value::String(unit.to_owned()),
        );
    }
    let entity = EntityState {
        entity_id: entity_id.to_owned(),
        state: new_state.to_owned(),
        attributes: attrs,
        last_changed: 100.0,
        last_updated: 100.0,
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
    };
    let ch = StateChange {
        entity_id: entity_id.to_owned(),
        old_state: old_state.map(str::to_owned),
        new_state: new_state.to_owned(),
        added,
        timestamp: 100.0,
        attribute: attribute.to_owned(),
    };
    (ch, entity)
}

fn ctx(person: &str, sleep: &str, alarm: &str) -> HouseholdContext {
    let mut persons = BTreeMap::new();
    persons.insert("person.sebastian".to_owned(), person.to_owned());
    let mut alarms = BTreeMap::new();
    alarms.insert("alarm_control_panel.alarmo".to_owned(), alarm.to_owned());
    HouseholdContext {
        persons,
        sleep_state: sleep.to_owned(),
        alarms,
        climate_actions: BTreeMap::new(),
    }
}

#[test]
fn ignores_config_domains_and_noisy_substrings() {
    let mut f = FilterHarness::new();
    let awake_home = ctx("home", "Awake", "armed_home");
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
        assert!(
            f.process(
                &change(eid, Some("off"), "on", "", "", false, "", &[]),
                &awake_home,
                |_| false
            )
            .is_none()
        );
    }
    for diag_eid in [
        "sensor.garage_power_monitor_phase_a_frequency",
        "sensor.garage_power_monitor_ct_clamp_a_daily_energy",
        "sensor.bedroom_2_bluetooth_proxy_wi_fi_signal",
        "sensor.bedroom_2_bluetooth_proxy_ip_address",
        "sensor.closet_1_rack_sensor_pressure",
    ] {
        assert!(
            f.process(
                &change(diag_eid, Some("on"), "unavailable", "", "", false, "", &[]),
                &awake_home,
                |_| false
            )
            .is_none()
        );
    }
}

#[test]
fn keeps_emporia_phase_voltage_with_deadband() {
    let mut f = FilterHarness::new();
    let awake_home = ctx("home", "Awake", "armed_home");
    let eid = "sensor.garage_power_monitor_phase_a_voltage";
    assert!(
        f.process(
            &change(eid, None, "124.0", "voltage", "V", true, "", &[]),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    assert!(
        f.process(
            &change(eid, Some("124.0"), "125.5", "voltage", "V", false, "", &[]),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    let ev = f
        .process(
            &change(eid, Some("125.5"), "120.5", "voltage", "V", false, "", &[]),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(ev.detail, "125.5V -> 120.5V");
}

#[test]
#[allow(clippy::too_many_lines)]
fn power_deadband_and_active_boundary_crossing() {
    let mut f = FilterHarness::new();
    let awake_home = ctx("home", "Awake", "armed_home");
    let eid = "sensor.kitchen_microwave_plug_power";
    f.process(
        &change(eid, None, "0.0", "power", "W", true, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(
        f.process(
            &change(eid, Some("0.0"), "4.0", "power", "W", false, "", &[]),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    let ev = f.process(
        &change(eid, Some("4.0"), "25.0", "power", "W", false, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(ev.is_some());
    assert!(
        f.process(
            &change(eid, Some("25.0"), "60.0", "power", "W", false, "", &[]),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    let ev2 = f.process(
        &change(eid, Some("60.0"), "110.0", "power", "W", false, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(ev2.is_some());

    let mut f_total = FilterHarness::new();
    let total_eid = "sensor.garage_power_monitor_total_power";
    f_total.process(
        &change(total_eid, None, "10.0", "power", "W", true, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(
        f_total
            .process(
                &change(
                    total_eid,
                    Some("10.0"),
                    "40.0",
                    "power",
                    "W",
                    false,
                    "",
                    &[]
                ),
                &awake_home,
                |_| false
            )
            .is_none()
    );
    assert!(
        f_total
            .process(
                &change(
                    total_eid,
                    Some("40.0"),
                    "220.0",
                    "power",
                    "W",
                    false,
                    "",
                    &[]
                ),
                &awake_home,
                |_| false
            )
            .is_some()
    );
    assert!(
        f_total
            .process(
                &change(
                    total_eid,
                    Some("220.0"),
                    "650.0",
                    "power",
                    "W",
                    false,
                    "",
                    &[]
                ),
                &awake_home,
                |_| false
            )
            .is_none()
    );
    let main_ev2 = f_total
        .process(
            &change(
                total_eid,
                Some("650.0"),
                "750.4",
                "power",
                "W",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(main_ev2.detail, "650W -> 750W");

    let mut f_phase = FilterHarness::new();
    let phase_a = "sensor.garage_power_monitor_phase_a_power";
    f_phase.process(
        &change(phase_a, None, "70.0", "power", "W", true, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(
        f_phase
            .process(
                &change(phase_a, Some("70.0"), "204.0", "power", "W", false, "", &[]),
                &awake_home,
                |_| false
            )
            .is_none()
    );
    assert!(
        f_phase
            .process(
                &change(
                    phase_a,
                    Some("204.0"),
                    "131.0",
                    "power",
                    "W",
                    false,
                    "",
                    &[]
                ),
                &awake_home,
                |_| false
            )
            .is_none()
    );
    let phase_ev = f_phase
        .process(
            &change(
                phase_a,
                Some("131.0"),
                "580.0",
                "power",
                "W",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(phase_ev.detail, "131W -> 580W");

    let ct11 = "sensor.garage_power_monitor_ct_clamp_11_power";
    let ct11_aliases = ["Bedroom 2, Bedroom 3 Receptacles Power", "Breaker 33 Power"];
    f.process(
        &change(ct11, None, "7.0", "power", "W", true, "", &ct11_aliases),
        &awake_home,
        |_| false,
    );
    assert!(
        f.process(
            &change(
                ct11,
                Some("7.0"),
                "61.37",
                "power",
                "W",
                false,
                "",
                &ct11_aliases
            ),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    let ct11_ev = f
        .process(
            &change(
                ct11,
                Some("61.37"),
                "160.2",
                "power",
                "W",
                false,
                "",
                &ct11_aliases,
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(ct11_ev.detail, "61W -> 160W");
    assert_eq!(
        ct11_ev.aliases,
        vec![
            "Bedroom 2, Bedroom 3 Receptacles Power".to_owned(),
            "Breaker 33 Power".to_owned()
        ]
    );
    let ct11_ev2 = f
        .process(
            &change(
                ct11,
                Some("160.2"),
                "7.91",
                "power",
                "W",
                false,
                "",
                &ct11_aliases,
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(ct11_ev2.detail, "160W -> 7.9W");

    let fridge_plug = "sensor.bedroom_2_mini_fridge_plug_power";
    f.process(
        &change(fridge_plug, None, "0.0", "power", "W", true, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(
        f.process(
            &change(
                fridge_plug,
                Some("0.0"),
                "58.1",
                "power",
                "W",
                false,
                "",
                &[]
            ),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    assert!(
        f.process(
            &change(
                fridge_plug,
                Some("58.1"),
                "200.0",
                "power",
                "W",
                false,
                "",
                &[]
            ),
            &awake_home,
            |_| false
        )
        .is_some()
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn motion_dedup_deadbands_and_hvac_attribute_detail() {
    let mut f = FilterHarness::new();
    let awake_home = ctx("home", "Awake", "armed_home");
    let asleep_home = ctx("home", "Asleep", "armed_home");
    let known: HashSet<&str> = [
        "binary_sensor.kitchen_motion_sensor_occupancy",
        "binary_sensor.kitchen_motion_sensor_filtered",
        "binary_sensor.bedroom_1_motion_sensor_occupancy",
        "binary_sensor.bedroom_1_motion_sensor_occupancy_filtered",
        "binary_sensor.living_room_motion_sensor_occupancy",
    ]
    .into_iter()
    .collect();

    assert!(
        f.process(
            &change(
                "binary_sensor.kitchen_motion_sensor_occupancy",
                Some("off"),
                "on",
                "motion",
                "",
                false,
                "",
                &[]
            ),
            &asleep_home,
            |id| known.contains(id)
        )
        .is_none()
    );
    assert!(
        f.process(
            &change(
                "binary_sensor.bedroom_1_motion_sensor_occupancy",
                Some("off"),
                "on",
                "motion",
                "",
                false,
                "",
                &[]
            ),
            &asleep_home,
            |id| known.contains(id)
        )
        .is_none()
    );
    let fault_raw = f
        .process(
            &change(
                "binary_sensor.kitchen_motion_sensor_occupancy",
                Some("off"),
                "unavailable",
                "motion",
                "",
                false,
                "",
                &[],
            ),
            &asleep_home,
            |id| known.contains(id),
        )
        .unwrap();
    assert!(fault_raw.urgent);

    let lr = f
        .process(
            &change(
                "binary_sensor.living_room_motion_sensor_occupancy",
                Some("off"),
                "on",
                "motion",
                "",
                false,
                "",
                &[],
            ),
            &asleep_home,
            |id| known.contains(id),
        )
        .unwrap();
    assert!(!lr.urgent);

    let temp_eid = "sensor.laundry_room_temp_hmd_sensor_temperature";
    f.process(
        &change(temp_eid, None, "70.0", "temperature", "°F", true, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(
        f.process(
            &change(
                temp_eid,
                Some("70.0"),
                "71.5",
                "temperature",
                "°F",
                false,
                "",
                &[]
            ),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    let temp_ev = f
        .process(
            &change(
                temp_eid,
                Some("71.5"),
                "72.1",
                "temperature",
                "°F",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(temp_ev.detail, "71.5°F -> 72.1°F");

    let hum_eid = "sensor.bathroom_1_temp_hmd_sensor_humidity";
    f.process(
        &change(hum_eid, None, "50.0", "humidity", "%", true, "", &[]),
        &awake_home,
        |_| false,
    );
    assert!(
        f.process(
            &change(
                hum_eid,
                Some("50.0"),
                "54.0",
                "humidity",
                "%",
                false,
                "",
                &[]
            ),
            &awake_home,
            |_| false
        )
        .is_none()
    );
    assert!(
        f.process(
            &change(
                hum_eid,
                Some("54.0"),
                "55.2",
                "humidity",
                "%",
                false,
                "",
                &[]
            ),
            &awake_home,
            |_| false
        )
        .is_some()
    );

    let hvac_ev = f
        .process(
            &change(
                "climate.hallway_2_thermostat",
                Some("idle"),
                "heating",
                "",
                "",
                false,
                "hvac_action",
                &[],
            ),
            &asleep_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(hvac_ev.detail, "hvac_action: idle -> heating");
    assert!(!hvac_ev.urgent);
}

#[test]
#[allow(clippy::too_many_lines)]
fn fault_transitions_always_pass_and_urgency_rules() {
    let mut f = FilterHarness::new();
    let awake_home = ctx("home", "Awake", "armed_home");
    let asleep_home = ctx("home", "Asleep", "armed_home");
    let away = ctx("not_home", "Awake", "armed_away");

    let eid = "sensor.kitchen_fridge_outlet_power_top";
    f.process(
        &change(eid, None, "65.0", "power", "W", true, "", &[]),
        &awake_home,
        |_| false,
    );
    let ev = f
        .process(
            &change(
                eid,
                Some("65.0"),
                "unavailable",
                "power",
                "W",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert!(ev.urgent);

    for (idx, c) in [&asleep_home, &away].into_iter().enumerate() {
        let mut fc = FilterHarness::new();
        let target = format!("{}.0", 950 + idx * 10);
        let p_ev = fc
            .process(
                &change(
                    "sensor.garage_power_monitor_total_power",
                    Some("400.0"),
                    &target,
                    "power",
                    "W",
                    false,
                    "",
                    &[],
                ),
                c,
                |_| false,
            )
            .unwrap();
        assert!(!p_ev.urgent);
        let sw_ev = fc
            .process(
                &change(
                    "switch.bedroom_2_pet_outlet_cat_feeder",
                    Some("off"),
                    "on",
                    "",
                    "",
                    false,
                    "",
                    &[],
                ),
                c,
                |_| false,
            )
            .unwrap();
        assert!(!sw_ev.urgent);
        let t_ev = fc
            .process(
                &change(
                    "sensor.kitchen_temp",
                    Some("70.0"),
                    "73.0",
                    "temperature",
                    "°F",
                    false,
                    "",
                    &[],
                ),
                c,
                |_| false,
            )
            .unwrap();
        assert!(!t_ev.urgent);
        let c_ev = fc
            .process(
                &change(
                    "climate.hallway_2_thermostat",
                    Some("heat_cool"),
                    "heat",
                    "",
                    "",
                    false,
                    "",
                    &[],
                ),
                c,
                |_| false,
            )
            .unwrap();
        assert!(!c_ev.urgent);
    }

    let desk_ev = f
        .process(
            &change(
                "cover.bedroom_2_desk",
                Some("open"),
                "unavailable",
                "",
                "",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert!(!desk_ev.urgent);
    let desk_height_ev = f
        .process(
            &change(
                "sensor.bedroom_2_desk_height",
                Some("49.9"),
                "unavailable",
                "",
                "in",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert_eq!(desk_height_ev.detail, "49.9in -> unavailable");
    let tv_ev = f
        .process(
            &change(
                "media_player.living_room_tv",
                Some("off"),
                "unavailable",
                "",
                "",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert!(!tv_ev.urgent);
    let garage_ev = f
        .process(
            &change(
                "cover.garage_door",
                Some("closed"),
                "open",
                "",
                "",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert!(garage_ev.urgent);

    for c in [&asleep_home, &away] {
        let lock_ev = f
            .process(
                &change(
                    "lock.kitchen_back_door_lock",
                    Some("locked"),
                    "unlocked",
                    "",
                    "",
                    false,
                    "",
                    &[],
                ),
                c,
                |_| false,
            )
            .unwrap();
        assert!(lock_ev.urgent);
        let door_ev = f
            .process(
                &change(
                    "binary_sensor.kitchen_back_door_sensor",
                    Some("off"),
                    "on",
                    "door",
                    "",
                    false,
                    "",
                    &[],
                ),
                c,
                |_| false,
            )
            .unwrap();
        assert!(door_ev.urgent);
    }

    let m_home = f
        .process(
            &change(
                "binary_sensor.kitchen_motion_sensor_filtered",
                Some("off"),
                "on",
                "motion",
                "",
                false,
                "",
                &[],
            ),
            &awake_home,
            |_| false,
        )
        .unwrap();
    assert!(!m_home.urgent);
    let m_asleep = f
        .process(
            &change(
                "binary_sensor.kitchen_motion_sensor_filtered",
                Some("off"),
                "on",
                "motion",
                "",
                false,
                "",
                &[],
            ),
            &asleep_home,
            |_| false,
        )
        .unwrap();
    assert!(!m_asleep.urgent);
    let m_away = f
        .process(
            &change(
                "binary_sensor.kitchen_motion_sensor_filtered",
                Some("off"),
                "on",
                "motion",
                "",
                false,
                "",
                &[],
            ),
            &away,
            |_| false,
        )
        .unwrap();
    assert!(m_away.urgent);
}
