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
    )
    return StateChange(
        entity_id=entity_id,
        old_state=old_state,
        new_state=new_state,
        entity=entity,
        added=added,
        timestamp=ts,
    )


class TelemetryFilterTest(unittest.TestCase):
    def setUp(self) -> None:
        self.f = TelemetryFilter()
        self.awake_home = {
            "persons": {"person.sebastian": "home"},
            "sleep_state": "Awake",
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
            "sensor.garage_emporia_vue_3_ct_clamp_12_opposite_phase_power",
        ):
            self.assertIsNone(self.f.process(_change(eid, "off", "on"), self.awake_home))

    def test_keeps_emporia_phase_voltage_with_deadband(self) -> None:
        eid = "sensor.garage_emporia_vue_3_phase_a_voltage"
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

        # Emporia main power uses 200W active threshold instead of 15W.
        main_eid = "sensor.garage_emporia_vue_3_total_power"
        self.f.process(_change(main_eid, None, "10.0", device_class="power", unit="W", added=True), self.awake_home)
        self.assertIsNone(
            self.f.process(_change(main_eid, "10.0", "40.0", device_class="power", unit="W"), self.awake_home)
        )
        main_ev = self.f.process(_change(main_eid, "40.0", "220.0", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(main_ev)

    def test_fault_transitions_always_pass_and_urgency_rules(self) -> None:
        eid = "sensor.kitchen_fridge_outlet_power_top"
        self.f.process(_change(eid, None, "65.0", device_class="power", unit="W", added=True), self.awake_home)
        ev = self.f.process(_change(eid, "65.0", "unavailable", device_class="power", unit="W"), self.awake_home)
        self.assertIsNotNone(ev)
        self.assertTrue(ev.urgent)

        # Normal motion while awake/home is not urgent, but urgent when away.
        m_home = self.f.process(
            _change("binary_sensor.kitchen_motion_sensor_filtered", "off", "on", device_class="motion"),
            self.awake_home,
        )
        self.assertIsNotNone(m_home)
        self.assertFalse(m_home.urgent)

        m_away = self.f.process(
            _change("binary_sensor.kitchen_motion_sensor_filtered", "off", "on", device_class="motion"),
            self.away,
        )
        self.assertIsNotNone(m_away)
        self.assertTrue(m_away.urgent)


if __name__ == "__main__":
    unittest.main()
