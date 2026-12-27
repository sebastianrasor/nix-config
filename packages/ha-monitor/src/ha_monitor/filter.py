"""Pure telemetry compression filter (zero anomaly classification)."""

from __future__ import annotations

from collections.abc import Collection
from dataclasses import dataclass
from typing import Any

from ha_monitor.state import StateChange

IGNORED_DOMAINS = frozenset(
    {
        "select",
        "number",
        "button",
        "update",
        "event",
        "scene",
        "script",
        "automation",
        "zone",
        "sun",
        "conversation",
        "stt",
        "tts",
        "camera",
        "weather",
        "notify",
        "counter",
        "input_datetime",
        "input_text",
    }
)

KEPT_DISCRETE_DOMAINS = frozenset(
    {
        "binary_sensor",
        "lock",
        "cover",
        "vacuum",
        "climate",
        "alarm_control_panel",
        "person",
        "device_tracker",
        "input_select",
        "input_boolean",
        "fan",
        "media_player",
        "alert",
        "light",
        "switch",
    }
)

IGNORED_SUBSTRINGS = (
    "_battery",
    "_current",
    "_active_current",
    "_dimmer_power",
    "_identify",
    "_linkquality",
    "_rssi",
    "_lqi",
    "_led_",
    "_light_rgb_indicator",
    "_transition",
    "_bypassable",
    "_fast",
    "_opposite_phase_power",
    "_daily_energy",
    "_monthly_energy",
    "_frequency",
    "_phase_angle",
    "_wi_fi_signal",
    "_wifi_signal",
    "_ip_address",
    "_pressure",
    "_uptime",
    "_esphome_version",
)

FAULT_STATES = frozenset(
    {"unavailable", "unknown", "error", "problem", "alarm_triggered", "triggered"}
)

URGENT_DEVICE_CLASSES = frozenset(
    {"moisture", "smoke", "gas", "problem", "safety", "tamper"}
)

URGENT_DOMAINS = frozenset({"alarm_control_panel", "lock", "cover", "alert"})


@dataclass(frozen=True)
class SemanticEvent:
    timestamp: float
    entity_id: str
    friendly_name: str
    kind: str  # "state_change" | "dwell_exceeded" | "sensor_flatlined"
    old_state: str | None
    new_state: str
    detail: str = ""
    urgent: bool = False
    aliases: tuple[str, ...] = ()


def _is_power_monitor_phase_voltage(entity_id: str) -> bool:
    return entity_id.startswith("sensor.garage_power_monitor_phase_") and entity_id.endswith(
        "_voltage"
    )


def _is_power_monitor_main_power(entity_id: str) -> bool:
    return entity_id in (
        "sensor.garage_power_monitor_total_power",
        "sensor.garage_power_monitor_phase_a_power",
        "sensor.garage_power_monitor_phase_b_power",
    )


def _is_power_monitor_branch_power(entity_id: str) -> bool:
    return (
        entity_id.startswith("sensor.garage_power_monitor_ct_clamp_")
        and entity_id.endswith("_power")
        and not _is_power_monitor_main_power(entity_id)
    )


def _is_fridge_power(entity_id: str) -> bool:
    return "fridge" in entity_id and entity_id.endswith(("_power", "_power_top"))


def _parse_float(value: str | None) -> float | None:
    if value is None:
        return None
    try:
        return float(value)
    except ValueError:
        return None


def _format_sensor_value(value: str | None, device_class: str, unit: str) -> str:
    if value is None:
        return "None"
    if value in FAULT_STATES:
        return value
    num = _parse_float(value)
    if num is None:
        return f"{value}{unit}" if unit else value
    if device_class == "power":
        return f"{num:.0f}{unit}" if abs(num) >= 10.0 else f"{num:.1f}{unit}"
    if device_class in ("temperature", "humidity", "voltage"):
        return f"{num:.1f}{unit}"
    return f"{value}{unit}" if unit else value


class TelemetryFilter:
    """Strips config chatter and numeric micro-jitter without dropping real events."""

    def __init__(
        self,
        temp_deadband: float = 2.0,
        humidity_deadband: float = 5.0,
        power_deadband: float = 75.0,
        branch_power_deadband: float = 150.0,
        main_power_deadband: float = 500.0,
        voltage_deadband: float = 3.0,
        outlet_active_watts: float = 15.0,
        main_active_watts: float = 200.0,
    ) -> None:
        self.temp_deadband = temp_deadband
        self.humidity_deadband = humidity_deadband
        self.power_deadband = power_deadband
        self.branch_power_deadband = branch_power_deadband
        self.main_power_deadband = main_power_deadband
        self.voltage_deadband = voltage_deadband
        self.outlet_active_watts = outlet_active_watts
        self.main_active_watts = main_active_watts
        self._last_emitted_numeric: dict[str, float] = {}

    def process(
        self,
        change: StateChange,
        household_ctx: dict[str, Any],
        known_entities: Collection[str] | None = None,
    ) -> SemanticEvent | None:
        if change.added:
            # Seed baseline numeric value without generating startup noise.
            if not change.attribute:
                val = _parse_float(change.new_state)
                if val is not None and change.entity.domain == "sensor":
                    self._last_emitted_numeric[change.entity_id] = val
            return None

        entity = change.entity
        eid = change.entity_id
        dom = entity.domain
        dc = entity.device_class

        if dom in IGNORED_DOMAINS:
            return None

        if any(sub in eid for sub in IGNORED_SUBSTRINGS):
            return None

        if "_voltage" in eid and not _is_power_monitor_phase_voltage(eid):
            return None

        is_fault_transition = (
            change.new_state in FAULT_STATES or change.old_state in FAULT_STATES
        )

        # Suppress raw Aqara P2 motion sensors when a filtered twin exists.
        if (
            dom == "binary_sensor"
            and eid.endswith("_motion_sensor_occupancy")
            and not is_fault_transition
            and known_entities is not None
            and (
                (eid + "_filtered") in known_entities
                or (eid.removesuffix("_occupancy") + "_filtered") in known_entities
            )
        ):
            return None

        if dom in KEPT_DISCRETE_DOMAINS:
            return self._make_event(change, household_ctx, is_fault_transition)

        if dom == "sensor":
            if dc not in ("temperature", "humidity", "power", "voltage"):
                if is_fault_transition:
                    return self._make_event(change, household_ctx, is_fault_transition)
                return None

            if dc == "voltage" and not _is_power_monitor_phase_voltage(eid):
                return None

            if is_fault_transition:
                new_num = _parse_float(change.new_state)
                if new_num is not None:
                    self._last_emitted_numeric[eid] = new_num
                else:
                    self._last_emitted_numeric.pop(eid, None)
                return self._make_event(change, household_ctx, is_fault_transition)

            new_num = _parse_float(change.new_state)
            if new_num is None:
                return None

            last_num = self._last_emitted_numeric.get(eid)
            if last_num is None:
                old_num = _parse_float(change.old_state)
                if old_num is None:
                    self._last_emitted_numeric[eid] = new_num
                    return None
                last_num = old_num
                self._last_emitted_numeric[eid] = old_num

            if not self._exceeds_deadband(eid, dc, last_num, new_num):
                return None

            self._last_emitted_numeric[eid] = new_num
            return self._make_event(change, household_ctx, is_fault_transition=False)

        return None

    def _exceeds_deadband(
        self, entity_id: str, device_class: str, old_val: float, new_val: float
    ) -> bool:
        delta = abs(new_val - old_val)
        if device_class == "temperature":
            return delta >= self.temp_deadband
        if device_class == "humidity":
            return delta >= self.humidity_deadband
        if device_class == "voltage":
            return delta >= self.voltage_deadband
        if device_class == "power":
            if _is_power_monitor_main_power(entity_id):
                if entity_id == "sensor.garage_power_monitor_total_power":
                    return delta >= self.main_power_deadband or (
                        (old_val < self.main_active_watts) != (new_val < self.main_active_watts)
                    )
                return delta >= self.main_power_deadband
            if _is_power_monitor_branch_power(entity_id) or _is_fridge_power(entity_id):
                return delta >= self.branch_power_deadband
            if delta >= self.power_deadband:
                return True
            return (old_val < self.outlet_active_watts) != (new_val < self.outlet_active_watts)
        return delta > 0

    def _make_event(
        self,
        change: StateChange,
        household_ctx: dict[str, Any],
        is_fault_transition: bool,
    ) -> SemanticEvent:
        entity = change.entity
        persons = household_ctx.get("persons", {})
        anyone_home = any(state == "home" for state in persons.values()) if persons else True
        sleep_state = household_ctx.get("sleep_state", "")
        alarms = household_ctx.get("alarms", {})
        armed_away = any(state == "armed_away" for state in alarms.values())
        away_or_armed_away = (not anyone_home) or armed_away
        asleep = sleep_state == "Asleep"
        is_security_cover = entity.domain == "cover" and not change.entity_id.endswith("_desk")
        is_non_urgent_fault_entity = (
            change.entity_id.endswith("_desk") or entity.domain == "media_player"
        )
        is_entry_sensor = entity.domain == "binary_sensor" and entity.device_class in (
            "door",
            "window",
            "garage_door",
            "opening",
            "lock",
        )
        is_motion_sensor = entity.domain == "binary_sensor" and entity.device_class in (
            "motion",
            "occupancy",
            "presence",
        )

        if change.attribute:
            urgent = is_fault_transition and change.new_state in FAULT_STATES
        else:
            urgent = (
                entity.device_class in URGENT_DEVICE_CLASSES
                or entity.domain in ("alarm_control_panel", "alert")
                or is_security_cover
                or (
                    is_fault_transition
                    and change.new_state in FAULT_STATES
                    and not is_non_urgent_fault_entity
                )
                or (
                    (asleep or away_or_armed_away)
                    and (
                        entity.domain in ("lock", "person")
                        or (is_entry_sensor and change.new_state == "on")
                    )
                )
                or (away_or_armed_away and is_motion_sensor and change.new_state == "on")
            )

        unit = entity.unit
        if change.attribute:
            detail = f"{change.attribute}: {change.old_state} -> {change.new_state}"
        elif entity.domain == "sensor" and entity.device_class in (
            "power",
            "temperature",
            "humidity",
            "voltage",
        ):
            old_fmt = _format_sensor_value(change.old_state, entity.device_class, unit)
            new_fmt = _format_sensor_value(change.new_state, entity.device_class, unit)
            detail = f"{old_fmt} -> {new_fmt}"
        elif unit:
            old_fmt = (
                str(change.old_state)
                if change.old_state is None or change.old_state in FAULT_STATES
                else f"{change.old_state}{unit}"
            )
            new_fmt = (
                change.new_state
                if change.new_state in FAULT_STATES
                else f"{change.new_state}{unit}"
            )
            detail = f"{old_fmt} -> {new_fmt}"
        else:
            detail = f"{change.old_state} -> {change.new_state}"

        return SemanticEvent(
            timestamp=change.timestamp,
            entity_id=change.entity_id,
            friendly_name=entity.friendly_name,
            kind="state_change",
            old_state=change.old_state,
            new_state=change.new_state,
            detail=detail,
            urgent=urgent,
            aliases=entity.aliases,
        )
