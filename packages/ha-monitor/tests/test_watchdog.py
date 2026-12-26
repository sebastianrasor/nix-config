"""Unit tests for SyntheticWatchdog."""

from __future__ import annotations

import unittest

from ha_monitor.state import EntityState, ShadowState
from ha_monitor.watchdog import SyntheticWatchdog


class SyntheticWatchdogTest(unittest.TestCase):
    def test_dwell_and_flatline_detection_and_cooldown(self) -> None:
        shadow = ShadowState()
        now = 100_000.0
        shadow.entities["binary_sensor.kitchen_bosch_fridgefreezer_fridge_door"] = EntityState(
            entity_id="binary_sensor.kitchen_bosch_fridgefreezer_fridge_door",
            state="on",
            attributes={"friendly_name": "Fridge Door"},
            last_changed=now - 700.0,
            last_updated=now - 700.0,
        )
        shadow.entities["vacuum.valetudo"] = EntityState(
            entity_id="vacuum.valetudo",
            state="error",
            attributes={"friendly_name": "Valetudo"},
            last_changed=now - 1000.0,
            last_updated=now - 1000.0,
        )
        shadow.entities["sensor.bedroom_1_temperature"] = EntityState(
            entity_id="sensor.bedroom_1_temperature",
            state="69.0",
            attributes={"device_class": "temperature", "unit_of_measurement": "°F"},
            last_changed=now - 30_000.0,
            last_updated=now - 30_000.0,
        )
        shadow.entities["sensor.home_dew_point"] = EntityState(
            entity_id="sensor.home_dew_point",
            state="24.0",
            attributes={"device_class": "temperature", "unit_of_measurement": "°F"},
            last_changed=now - 40_000.0,
            last_updated=now - 40_000.0,
        )
        shadow.entities["sensor.bathroom_1_humidity"] = EntityState(
            entity_id="sensor.bathroom_1_humidity",
            state="78.0",
            attributes={"device_class": "humidity", "unit_of_measurement": "%"},
            last_changed=now,
            last_updated=now,
        )

        wd = SyntheticWatchdog()
        first = wd.scan(shadow, now)
        kinds = {(e.kind, e.entity_id) for e in first}
        self.assertIn(("dwell_exceeded", "binary_sensor.kitchen_bosch_fridgefreezer_fridge_door"), kinds)
        self.assertIn(("dwell_exceeded", "vacuum.valetudo"), kinds)
        self.assertIn(("sensor_flatlined", "sensor.bedroom_1_temperature"), kinds)
        self.assertNotIn(("sensor_flatlined", "sensor.home_dew_point"), kinds)
        self.assertNotIn(("dwell_exceeded", "sensor.bathroom_1_humidity"), kinds)

        # Within cooldown: suppressed.
        self.assertEqual(wd.scan(shadow, now + 60.0), [])

        # After humidity dwell elapsed (2700s): fires once.
        later = wd.scan(shadow, now + 2800.0)
        self.assertEqual(
            {(e.kind, e.entity_id) for e in later},
            {("dwell_exceeded", "sensor.bathroom_1_humidity")},
        )

        # Resolve door, re-open past dwell: cooldown was cleared so it fires again.
        shadow.entities["binary_sensor.kitchen_bosch_fridgefreezer_fridge_door"].state = "off"
        wd.scan(shadow, now + 2900.0)
        shadow.entities["binary_sensor.kitchen_bosch_fridgefreezer_fridge_door"].state = "on"
        shadow.entities["binary_sensor.kitchen_bosch_fridgefreezer_fridge_door"].last_changed = now + 2900.0
        reopened = wd.scan(shadow, now + 3600.0)
        self.assertEqual(
            [(e.kind, e.entity_id) for e in reopened],
            [("dwell_exceeded", "binary_sensor.kitchen_bosch_fridgefreezer_fridge_door")],
        )

    def test_window_open_while_hvac_active(self) -> None:
        shadow = ShadowState()
        now = 50_000.0
        shadow.entities["climate.hallway_2_thermostat"] = EntityState(
            entity_id="climate.hallway_2_thermostat",
            state="heat_cool",
            attributes={"hvac_action": "heating"},
            last_changed=now - 100.0,
            last_updated=now - 100.0,
        )
        shadow.entities["binary_sensor.bedroom_1_window"] = EntityState(
            entity_id="binary_sensor.bedroom_1_window",
            state="on",
            attributes={"device_class": "window", "friendly_name": "Bedroom 1 Window"},
            last_changed=now - 1500.0,
            last_updated=now - 1500.0,
        )
        wd = SyntheticWatchdog()
        events = wd.scan(shadow, now)
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0].kind, "dwell_exceeded")
        self.assertEqual(events[0].entity_id, "binary_sensor.bedroom_1_window")


if __name__ == "__main__":
    unittest.main()
