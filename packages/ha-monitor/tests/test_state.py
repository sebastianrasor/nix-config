"""Unit tests for ShadowState."""

from __future__ import annotations

import unittest

from ha_monitor.state import ShadowState


class ShadowStateTest(unittest.TestCase):
    def test_added_changed_removed_and_attr_removal(self) -> None:
        shadow = ShadowState()
        added = shadow.apply_event(
            {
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
            },
            now=200.0,
        )
        self.assertEqual(len(added), 3)
        self.assertEqual(shadow.entities["binary_sensor.front_door"].last_updated, 105.0)
        self.assertEqual(shadow.entities["sensor.kitchen_temp"].last_updated, 100.0)

        # Change with dict-form '-' attr removal and omitted lu (falls back to lc).
        changed = shadow.apply_event(
            {
                "c": {
                    "binary_sensor.front_door": {
                        "+": {"s": "on", "lc": 210.0},
                        "-": {"a": ["extra"]},
                    }
                }
            },
            now=220.0,
        )
        self.assertEqual(len(changed), 1)
        door = shadow.entities["binary_sensor.front_door"]
        self.assertEqual(door.state, "on")
        self.assertNotIn("extra", door.attributes)
        self.assertEqual(door.last_changed, 210.0)
        self.assertEqual(door.last_updated, 210.0)

        # Change with list-form '-' attr removal and omitted lc (preserves prior lc).
        changed_attr = shadow.apply_event(
            {
                "c": {
                    "binary_sensor.front_door": {
                        "+": {"a": {"note": "ajar"}, "lu": 230.0},
                        "-": ["note"],
                    }
                }
            },
            now=230.0,
        )
        self.assertEqual(changed_attr, [])
        door = shadow.entities["binary_sensor.front_door"]
        self.assertEqual(door.last_changed, 210.0)
        self.assertEqual(door.last_updated, 230.0)
        self.assertNotIn("note", door.attributes)

        # Remove entity.
        shadow.apply_event({"r": ["sensor.kitchen_temp"]}, now=240.0)
        self.assertNotIn("sensor.kitchen_temp", shadow.entities)

    def test_context_summary_includes_key_household_fields(self) -> None:
        shadow = ShadowState()
        shadow.apply_event(
            {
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
                    "binary_sensor.back_door": {
                        "s": "on",
                        "a": {"device_class": "door", "friendly_name": "Back Door"},
                        "lc": 1.0,
                    },
                    "sensor.closet_outlet_power_top": {
                        "s": "263.3",
                        "a": {"device_class": "power", "friendly_name": "Closet Outlet Power (top)"},
                        "lc": 1.0,
                    },
                }
            },
            now=1700000000.0,
        )
        summary = shadow.build_context_summary(1700000000.0)
        self.assertIn("sleep_state=Asleep", summary)
        self.assertIn("alarmo=armed_home", summary)
        self.assertIn("Back Door", summary)
        self.assertIn("Closet Outlet=263W", summary)


if __name__ == "__main__":
    unittest.main()
