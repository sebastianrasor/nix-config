"""Unit tests for TelemetryFilter."""

from __future__ import annotations

import unittest

from ha_monitor.filter import TelemetryFilter
from ha_monitor.state import EntityState, StateChange


def _change(
    entity_id: str,
    old_state: str | None,
    new_state: str,
    *,
    device_class: str = "",
    unit: str = "",
    added: bool = False,
    ts: float = 100.0,
    attribute: str = "",
    aliases: tuple[str, ...] = (),
) -> StateChange:
    attrs = {"friendly_name": entity_id}
    if device_class:
        attrs["device_class"] = device_class
    if unit:
        attrs["unit_of_measurement"] = unit
    entity = EntityState(
        entity_id=entity_id,
        state=new_state,
        attributes=attrs,
        last_changed=ts,
        last_updated=ts,
        aliases=aliases,
    )
    return StateChange(
        entity_id=entity_id,
        old_state=old_state,
        new_state=new_state,
        entity=entity,
        added=added,
        timestamp=ts,
        attribute=attribute,
    )


class TelemetryFilterTest(unittest.TestCase):
    def setUp(self) -> None:
        self.f = TelemetryFilter()
        self.awake_home = {
            "persons": {"person.sebastian": "home"},
            "sleep_state": "Awake",
            "alarms": {"alarm_control_panel.alarmo": "armed_home"},
        }
        self.asleep_home = {
            "persons": {"person.sebastian": "home"},
            "sleep_state": "Asleep",
            "alarms": {"alarm_control_panel.alarmo": "armed_home"},
        }
        self.away = {
            "persons": {"person.sebastian": "not_home"},
            "sleep_state": "Awake",
            "alarms": {"alarm_control_panel.alarmo": "armed_away"},
        }

    def test_ignores_config_domains_and_noisy_substrings(self) -> None:
        for eid in (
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
        ):
            self.assertIsNone(self.f.process(_change(eid, "off", "on"), self.awake_home))

        for diag_eid in (
            "sensor.garage_power_monitor_phase_a_frequency",
            "sensor.garage_power_monitor_ct_clamp_a_daily_energy",
            "sensor.bedroom_2_bluetooth_proxy_wi_fi_signal",
            "sensor.bedroom_2_bluetooth_proxy_ip_address",
            "sensor.closet_1_rack_sensor_pressure",
        ):
            self.assertIsNone(
                self.f.process(_change(diag_eid, "on", "unavailable"), self.awake_home)
            )

    def test_keeps_emporia_phase_voltage_with_deadband(self) -> None:
        eid = "sensor.garage_power_monitor_phase_a_voltage"
        self.assertIsNone(
            self.f.process(_change(eid, None, "124.0", device_class="voltage", unit="V", added=True), self.awake_home)
        )
        self.assertIsNone(
            self.f.process(_change(eid, "124.0", "125.5", device_class="voltage", unit="V"), self.awake_home)
        )
        ev = self.f.process(_change(eid, "125.5", "120.5", device_class="voltage", unit="V"), self.awake_home)
        self.assertIsNotNone(ev)
        self.assertEqual(ev.detail, "125.5V -> 120.5V")

    def test_power_deadband_and_active_boundary_crossing(self) -> None:
        eid = "sensor.kitchen_microwave_plug_power"
        self.f.process(_change(eid, None, "0.0", device_class="power", unit="W", added=True), self.awake_home)
        self.assertIsNone(
            self.f.process(_change(eid, "0.0", "4.0", device_class="power", unit="W"), self.awake_home)
        )
        # Crossing <15W to >=15W emits even though delta < 75W.
        ev = self.f.process(_change(eid, "4.0", "25.0", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(ev)
        # Small fluctuation inside active band suppressed.
        self.assertIsNone(
            self.f.process(_change(eid, "25.0", "60.0", device_class="power", unit="W"), self.awake_home)
        )
        # Large delta >=75W from last emitted (25W) emits.
        ev2 = self.f.process(_change(eid, "60.0", "110.0", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(ev2)

        # Emporia total_power uses 500W deadband + 200W active threshold; phase_a/phase_b use pure 500W deadband.
        f_total = TelemetryFilter()
        total_eid = "sensor.garage_power_monitor_total_power"
        f_total.process(_change(total_eid, None, "10.0", device_class="power", unit="W", added=True), self.awake_home)
        self.assertIsNone(
            f_total.process(_change(total_eid, "10.0", "40.0", device_class="power", unit="W"), self.awake_home)
        )
        main_ev = f_total.process(_change(total_eid, "40.0", "220.0", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(main_ev)
        # Delta < 500W inside active band suppressed.
        self.assertIsNone(
            f_total.process(_change(total_eid, "220.0", "650.0", device_class="power", unit="W"), self.awake_home)
        )
        # Delta >= 500W from last emitted (220W) emits rounded watts.
        main_ev2 = f_total.process(_change(total_eid, "650.0", "750.4", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(main_ev2)
        self.assertEqual(main_ev2.detail, "650W -> 750W")

        f_phase = TelemetryFilter()
        phase_a = "sensor.garage_power_monitor_phase_a_power"
        f_phase.process(_change(phase_a, None, "70.0", device_class="power", unit="W", added=True), self.awake_home)
        self.assertIsNone(
            f_phase.process(_change(phase_a, "70.0", "204.0", device_class="power", unit="W"), self.awake_home)
        )
        self.assertIsNone(
            f_phase.process(_change(phase_a, "204.0", "131.0", device_class="power", unit="W"), self.awake_home)
        )
        phase_ev = f_phase.process(_change(phase_a, "131.0", "580.0", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(phase_ev)
        self.assertEqual(phase_ev.detail, "131W -> 580W")

        # Emporia branch CT and fridge plugs use 150W deadband with no 15W crossing noise.
        ct11 = "sensor.garage_power_monitor_ct_clamp_11_power"
        ct11_aliases = ("Bedroom 2, Bedroom 3 Receptacles Power", "Breaker 33 Power")
        self.f.process(_change(ct11, None, "7.0", device_class="power", unit="W", added=True, aliases=ct11_aliases), self.awake_home)
        self.assertIsNone(
            self.f.process(_change(ct11, "7.0", "61.37", device_class="power", unit="W", aliases=ct11_aliases), self.awake_home)
        )
        ct11_ev = self.f.process(_change(ct11, "61.37", "160.2", device_class="power", unit="W", aliases=ct11_aliases), self.awake_home)
        self.assertIsNotNone(ct11_ev)
        self.assertEqual(ct11_ev.detail, "61W -> 160W")
        self.assertEqual(ct11_ev.aliases, ct11_aliases)
        # Small drop <150W down below 10W rounds cleanly when emitted via large delta.
        ct11_ev2 = self.f.process(_change(ct11, "160.2", "7.91", device_class="power", unit="W", aliases=ct11_aliases), self.awake_home)
        self.assertIsNotNone(ct11_ev2)
        self.assertEqual(ct11_ev2.detail, "160W -> 7.9W")

        fridge_plug = "sensor.bedroom_2_mini_fridge_plug_power"
        self.f.process(_change(fridge_plug, None, "0.0", device_class="power", unit="W", added=True), self.awake_home)
        self.assertIsNone(
            self.f.process(_change(fridge_plug, "0.0", "58.1", device_class="power", unit="W"), self.awake_home)
        )
        self.assertIsNotNone(
            self.f.process(_change(fridge_plug, "58.1", "200.0", device_class="power", unit="W"), self.awake_home)
        )

    def test_motion_dedup_deadbands_and_hvac_attribute_detail(self) -> None:
        known = {
            "binary_sensor.kitchen_motion_sensor_occupancy",
            "binary_sensor.kitchen_motion_sensor_filtered",
            "binary_sensor.bedroom_1_motion_sensor_occupancy",
            "binary_sensor.bedroom_1_motion_sensor_occupancy_filtered",
            "binary_sensor.living_room_motion_sensor_occupancy",
        }
        # Raw occupancy suppressed when _filtered or _occupancy_filtered twin exists, except on fault transitions.
        self.assertIsNone(
            self.f.process(
                _change("binary_sensor.kitchen_motion_sensor_occupancy", "off", "on", device_class="motion"),
                self.asleep_home,
                known_entities=known,
            )
        )
        self.assertIsNone(
            self.f.process(
                _change("binary_sensor.bedroom_1_motion_sensor_occupancy", "off", "on", device_class="motion"),
                self.asleep_home,
                known_entities=known,
            )
        )
        fault_raw = self.f.process(
            _change("binary_sensor.kitchen_motion_sensor_occupancy", "off", "unavailable", device_class="motion"),
            self.asleep_home,
            known_entities=known,
        )
        self.assertIsNotNone(fault_raw)
        self.assertTrue(fault_raw.urgent)
        # Occupancy without _filtered twin still passes.
        lr = self.f.process(
            _change("binary_sensor.living_room_motion_sensor_occupancy", "off", "on", device_class="motion"),
            self.asleep_home,
            known_entities=known,
        )
        self.assertIsNotNone(lr)
        self.assertFalse(lr.urgent)

        # Temperature deadband is 2.0°F and humidity deadband is 5.0%.
        temp_eid = "sensor.laundry_room_temp_hmd_sensor_temperature"
        self.f.process(_change(temp_eid, None, "70.0", device_class="temperature", unit="°F", added=True), self.awake_home)
        self.assertIsNone(
            self.f.process(_change(temp_eid, "70.0", "71.5", device_class="temperature", unit="°F"), self.awake_home)
        )
        temp_ev = self.f.process(_change(temp_eid, "71.5", "72.1", device_class="temperature", unit="°F"), self.awake_home)
        self.assertIsNotNone(temp_ev)
        self.assertEqual(temp_ev.detail, "71.5°F -> 72.1°F")

        hum_eid = "sensor.bathroom_1_temp_hmd_sensor_humidity"
        self.f.process(_change(hum_eid, None, "50.0", device_class="humidity", unit="%", added=True), self.awake_home)
        self.assertIsNone(
            self.f.process(_change(hum_eid, "50.0", "54.0", device_class="humidity", unit="%"), self.awake_home)
        )
        self.assertIsNotNone(
            self.f.process(_change(hum_eid, "54.0", "55.2", device_class="humidity", unit="%"), self.awake_home)
        )

        # Climate hvac_action attribute transition formats clearly and is non-urgent.
        hvac_ev = self.f.process(
            _change("climate.hallway_2_thermostat", "idle", "heating", attribute="hvac_action"),
            self.asleep_home,
        )
        self.assertIsNotNone(hvac_ev)
        self.assertEqual(hvac_ev.detail, "hvac_action: idle -> heating")
        self.assertFalse(hvac_ev.urgent)

    def test_fault_transitions_always_pass_and_urgency_rules(self) -> None:
        eid = "sensor.kitchen_fridge_outlet_power_top"
        self.f.process(_change(eid, None, "65.0", device_class="power", unit="W", added=True), self.awake_home)
        ev = self.f.process(_change(eid, "65.0", "unavailable", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(ev)
        self.assertTrue(ev.urgent)

        # Routine power, temp, climate, and switch events are non-urgent even while Asleep or away.
        for idx, ctx in enumerate((self.asleep_home, self.away)):
            f = TelemetryFilter()
            p_ev = f.process(
                _change(
                    "sensor.garage_power_monitor_total_power",
                    "400.0",
                    str(950.0 + idx * 10),
                    device_class="power",
                    unit="W",
                ),
                ctx,
            )
            self.assertIsNotNone(p_ev)
            self.assertFalse(p_ev.urgent)
            sw_ev = f.process(
                _change("switch.bedroom_2_pet_outlet_cat_feeder", "off", "on"),
                ctx,
            )
            self.assertIsNotNone(sw_ev)
            self.assertFalse(sw_ev.urgent)
            t_ev = f.process(
                _change("sensor.kitchen_temp", "70.0", "73.0", device_class="temperature", unit="°F"),
                ctx,
            )
            self.assertIsNotNone(t_ev)
            self.assertFalse(t_ev.urgent)
            c_ev = f.process(
                _change("climate.hallway_2_thermostat", "heat_cool", "heat"),
                ctx,
            )
            self.assertIsNotNone(c_ev)
            self.assertFalse(c_ev.urgent)

        # Desk cover and media_player unavailable are non-urgent; garage door is urgent.
        desk_ev = self.f.process(_change("cover.bedroom_2_desk", "open", "unavailable"), self.awake_home)
        self.assertIsNotNone(desk_ev)
        self.assertFalse(desk_ev.urgent)
        desk_height_ev = self.f.process(
            _change("sensor.bedroom_2_desk_height", "49.9", "unavailable", unit="in"),
            self.awake_home,
        )
        self.assertIsNotNone(desk_height_ev)
        self.assertEqual(desk_height_ev.detail, "49.9in -> unavailable")
        tv_ev = self.f.process(_change("media_player.living_room_tv", "off", "unavailable"), self.awake_home)
        self.assertIsNotNone(tv_ev)
        self.assertFalse(tv_ev.urgent)
        garage_ev = self.f.process(_change("cover.garage_door", "closed", "open"), self.awake_home)
        self.assertIsNotNone(garage_ev)
        self.assertTrue(garage_ev.urgent)

        # Locks and entry sensors opening are urgent while Asleep or away.
        for ctx in (self.asleep_home, self.away):
            lock_ev = self.f.process(_change("lock.kitchen_back_door_lock", "locked", "unlocked"), ctx)
            self.assertIsNotNone(lock_ev)
            self.assertTrue(lock_ev.urgent)
            door_ev = self.f.process(
                _change("binary_sensor.kitchen_back_door_sensor", "off", "on", device_class="door"),
                ctx,
            )
            self.assertIsNotNone(door_ev)
            self.assertTrue(door_ev.urgent)

        # Motion: non-urgent when awake/home or asleep/home; urgent when away.
        m_home = self.f.process(
            _change("binary_sensor.kitchen_motion_sensor_filtered", "off", "on", device_class="motion"),
            self.awake_home,
        )
        self.assertIsNotNone(m_home)
        self.assertFalse(m_home.urgent)

        m_asleep = self.f.process(
            _change("binary_sensor.kitchen_motion_sensor_filtered", "off", "on", device_class="motion"),
            self.asleep_home,
        )
        self.assertIsNotNone(m_asleep)
        self.assertFalse(m_asleep.urgent)

        m_away = self.f.process(
            _change("binary_sensor.kitchen_motion_sensor_filtered", "off", "on", device_class="motion"),
            self.away,
        )
        self.assertIsNotNone(m_away)
        self.assertTrue(m_away.urgent)


if __name__ == "__main__":
    unittest.main()
