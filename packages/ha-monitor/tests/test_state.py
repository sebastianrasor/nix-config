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
            },
            now=1700000000.0,
        )
        summary = shadow.build_context_summary(1700000000.0)
        self.assertIn("sleep_state=Asleep", summary)
        self.assertIn("alarmo=armed_home", summary)
        self.assertIn("hvac_action=heating", summary)
        self.assertIn("kitchen_back_door_sensor", summary)
        self.assertIn("bathroom_1=68.1°F", summary)
        self.assertIn("bedroom_1=70.4°F", summary)
        self.assertIn("closet_1_outlet=263W", summary)

    def test_aliases_persist_across_reset_update_live_and_format_top_power(self) -> None:
        shadow = ShadowState()
        shadow.set_aliases(
            {
                "sensor.garage_power_monitor_ct_clamp_10_power": (
                    "Bedroom 1, Closet 1 Receptacles Power",
                    "Breaker 32 Power",
                ),
                "sensor.garage_power_monitor_ct_clamp_5_power": (
                    "Back Porch, Bedroom 2, Bedroom 3, Bathroom 2, Hallway 2, Kitchen, Living Room Lights Power",
                ),
            }
        )
        # Reconnect reset() must preserve cached entity_aliases.
        shadow.reset()
        shadow.apply_event(
            {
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
            },
            now=10.0,
        )
        self.assertEqual(
            shadow.entities["sensor.garage_power_monitor_ct_clamp_10_power"].aliases,
            ("Bedroom 1, Closet 1 Receptacles Power", "Breaker 32 Power"),
        )
        summary = shadow.build_context_summary(20.0)
        self.assertIn(
            "garage_power_monitor_ct_clamp_10(Bedroom 1, Closet 1 Receptacles)=287W",
            summary,
        )
        self.assertIn(
            "garage_power_monitor_ct_clamp_5(Back Porch, Bedroom 2, Bedroom 3, Bathroom 2,...)=120W",
            summary,
        )
        self.assertIn("closet_1_rack_outlet=263W", summary)

        # Updating state preserves aliases; live set_aliases updates existing entities in place.
        shadow.apply_event(
            {
                "c": {
                    "sensor.garage_power_monitor_ct_clamp_10_power": {
                        "+": {"s": "301.0"}
                    }
                }
            },
            now=25.0,
        )
        self.assertEqual(
            shadow.entities["sensor.garage_power_monitor_ct_clamp_10_power"].aliases,
            ("Bedroom 1, Closet 1 Receptacles Power", "Breaker 32 Power"),
        )
        shadow.set_aliases(
            {
                "sensor.garage_power_monitor_ct_clamp_10_power": ("Homelab Rack Power",),
            }
        )
        self.assertEqual(
            shadow.entities["sensor.garage_power_monitor_ct_clamp_10_power"].aliases,
            ("Homelab Rack Power",),
        )
        self.assertEqual(
            shadow.entities["sensor.garage_power_monitor_ct_clamp_5_power"].aliases,
            (),
        )
        updated_summary = shadow.build_context_summary(30.0)
        self.assertIn("garage_power_monitor_ct_clamp_10(Homelab Rack)=301W", updated_summary)
        self.assertIn("garage_power_monitor_ct_clamp_5=120W", updated_summary)

    def test_climate_attribute_transitions_stopped_heating_desk_and_reset(self) -> None:
        shadow = ShadowState()
        shadow.apply_event(
            {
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
            },
            now=100.0,
        )

        # Desk cover omitted from Open:, garage door included.
        summary_initial = shadow.build_context_summary(100.0)
        self.assertNotIn("bedroom_2_desk", summary_initial)
        self.assertIn("garage_door(open)", summary_initial)

        # hvac_action idle -> heating and fan_mode off -> on emit attribute StateChanges (even without lu).
        changes = shadow.apply_event(
            {
                "c": {
                    "climate.hallway_2_thermostat": {
                        "+": {"a": {"hvac_action": "heating", "fan_mode": "on"}}
                    }
                }
            },
            now=150.0,
        )
        attr_map = {(c.attribute, c.old_state, c.new_state) for c in changes}
        self.assertIn(("hvac_action", "idle", "heating"), attr_map)
        self.assertIn(("fan_mode", "off", "on"), attr_map)
        self.assertEqual(
            shadow.household_context()["climate_actions"]["climate.hallway_2_thermostat"],
            "heating",
        )
        summary_heating = shadow.build_context_summary(160.0)
        self.assertIn("hvac_action=heating", summary_heating)
        self.assertIn("fan=on", summary_heating)

        # hvac_action heating -> idle records stopped_heating for up to 300s.
        stop_changes = shadow.apply_event(
            {
                "c": {
                    "climate.hallway_2_thermostat": {
                        "+": {"a": {"hvac_action": "idle", "fan_mode": "off"}, "lu": 200.0}
                    }
                }
            },
            now=200.0,
        )
        self.assertEqual(len(stop_changes), 2)
        summary_after_85s = shadow.build_context_summary(285.0)
        self.assertIn("hvac_action=idle, stopped_heating=85s_ago", summary_after_85s)
        self.assertNotIn("fan=", summary_after_85s)
        summary_after_301s = shadow.build_context_summary(501.0)
        self.assertNotIn("stopped_heating", summary_after_301s)

        # reset clears entities and HVAC history.
        shadow.reset()
        self.assertEqual(shadow.entities, {})
        self.assertNotIn("stopped_heating", shadow.build_context_summary(285.0))


if __name__ == "__main__":
    unittest.main()
