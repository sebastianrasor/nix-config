"""Synthetic absence/dwell/flatline events for the event-driven stream."""

from __future__ import annotations

from ha_monitor.filter import SemanticEvent
from ha_monitor.state import ShadowState

SKIP_FLATLINE_SUBSTRINGS = (
    "_battery",
    "dew_point",
    "heat_index",
    "wind_chill",
    "apparent_temperature",
    "hallway_2_temperature_sensor",
    "nest_temperature_sensor",
)


class SyntheticWatchdog:
    """Emits dwell_exceeded and sensor_flatlined events from ShadowState."""

    def __init__(
        self,
        door_dwell_seconds: float = 600.0,
        window_hvac_dwell_seconds: float = 1200.0,
        humidity_threshold: float = 70.0,
        humidity_dwell_seconds: float = 2700.0,
        vacuum_error_dwell_seconds: float = 10800.0,
        appliance_running_dwell_seconds: float = 14400.0,
        flatline_seconds: float = 28800.0,
        repeat_cooldown_seconds: float = 43200.0,
    ) -> None:
        self.door_dwell_seconds = door_dwell_seconds
        self.window_hvac_dwell_seconds = window_hvac_dwell_seconds
        self.humidity_threshold = humidity_threshold
        self.humidity_dwell_seconds = humidity_dwell_seconds
        self.vacuum_error_dwell_seconds = vacuum_error_dwell_seconds
        self.appliance_running_dwell_seconds = appliance_running_dwell_seconds
        self.flatline_seconds = flatline_seconds
        self.repeat_cooldown_seconds = repeat_cooldown_seconds
        self._high_humidity_since: dict[str, float] = {}
        self._last_emitted: dict[tuple[str, str], float] = {}

    def scan(self, shadow: ShadowState, now: float) -> list[SemanticEvent]:
        events: list[SemanticEvent] = []
        active_keys: set[tuple[str, str]] = set()

        hvac_active = any(
            e.domain == "climate"
            and str(e.attributes.get("hvac_action", "")) in ("heating", "cooling")
            for e in shadow.entities.values()
        )

        for eid, entity in sorted(shadow.entities.items()):
            dom = entity.domain
            dc = entity.device_class
            st = entity.state
            elapsed_changed = max(0.0, now - entity.last_changed) if entity.last_changed > 0 else 0.0
            elapsed_updated = max(0.0, now - entity.last_updated) if entity.last_updated > 0 else 0.0

            if dom == "binary_sensor" and "_bypassable" not in eid:
                if (
                    dc in ("door", "garage_door")
                    or eid.endswith(("_fridge_door", "_freezer_door"))
                ) and st == "on" and elapsed_changed >= self.door_dwell_seconds:
                    key = ("dwell_exceeded", eid)
                    active_keys.add(key)
                    if self._should_emit(key, now):
                        events.append(
                            SemanticEvent(
                                timestamp=now,
                                entity_id=eid,
                                friendly_name=entity.friendly_name,
                                kind="dwell_exceeded",
                                old_state=st,
                                new_state=st,
                                detail=f"open for {elapsed_changed / 60:.0f} min",
                                urgent=True,
                                aliases=entity.aliases,
                            )
                        )
                elif (
                    dc == "window"
                    and st == "on"
                    and hvac_active
                    and elapsed_changed >= self.window_hvac_dwell_seconds
                ):
                    key = ("dwell_exceeded", eid)
                    active_keys.add(key)
                    if self._should_emit(key, now):
                        events.append(
                            SemanticEvent(
                                timestamp=now,
                                entity_id=eid,
                                friendly_name=entity.friendly_name,
                                kind="dwell_exceeded",
                                old_state=st,
                                new_state=st,
                                detail=f"window open {elapsed_changed / 60:.0f} min while HVAC active",
                                urgent=False,
                                aliases=entity.aliases,
                            )
                        )

            elif dom == "cover" and eid == "cover.garage_door" and st == "open":
                if elapsed_changed >= self.door_dwell_seconds:
                    key = ("dwell_exceeded", eid)
                    active_keys.add(key)
                    if self._should_emit(key, now):
                        events.append(
                            SemanticEvent(
                                timestamp=now,
                                entity_id=eid,
                                friendly_name=entity.friendly_name,
                                kind="dwell_exceeded",
                                old_state=st,
                                new_state=st,
                                detail=f"garage door open for {elapsed_changed / 60:.0f} min",
                                urgent=True,
                                aliases=entity.aliases,
                            )
                        )

            elif dom == "vacuum" and st == "error" and elapsed_changed >= self.vacuum_error_dwell_seconds:
                key = ("dwell_exceeded", eid)
                active_keys.add(key)
                if self._should_emit(key, now):
                    events.append(
                        SemanticEvent(
                            timestamp=now,
                            entity_id=eid,
                            friendly_name=entity.friendly_name,
                            kind="dwell_exceeded",
                            old_state=st,
                            new_state=st,
                            detail=f"stuck in error for {elapsed_changed / 60:.0f} min",
                            urgent=False,
                            aliases=entity.aliases,
                        )
                    )

            elif (
                dom == "input_boolean"
                and eid.endswith("_running")
                and st == "on"
                and elapsed_changed >= self.appliance_running_dwell_seconds
            ):
                key = ("dwell_exceeded", eid)
                active_keys.add(key)
                if self._should_emit(key, now):
                    events.append(
                        SemanticEvent(
                            timestamp=now,
                            entity_id=eid,
                            friendly_name=entity.friendly_name,
                            kind="dwell_exceeded",
                            old_state=st,
                            new_state=st,
                            detail=f"running for {elapsed_changed / 3600:.1f} h",
                            urgent=False,
                            aliases=entity.aliases,
                        )
                    )

            elif dom == "sensor" and dc == "humidity" and "bathroom" in eid and "mold" not in eid:
                try:
                    hum = float(st)
                except ValueError:
                    self._high_humidity_since.pop(eid, None)
                    hum = None
                if hum is not None and hum > self.humidity_threshold:
                    since = self._high_humidity_since.setdefault(eid, now)
                    if now - since >= self.humidity_dwell_seconds:
                        key = ("dwell_exceeded", eid)
                        active_keys.add(key)
                        if self._should_emit(key, now):
                            events.append(
                                SemanticEvent(
                                    timestamp=now,
                                    entity_id=eid,
                                    friendly_name=entity.friendly_name,
                                    kind="dwell_exceeded",
                                    old_state=st,
                                    new_state=st,
                                    detail=f"humidity {hum:.1f}% above {self.humidity_threshold:.0f}% for {(now - since) / 60:.0f} min",
                                    urgent=False,
                                    aliases=entity.aliases,
                                )
                            )
                else:
                    self._high_humidity_since.pop(eid, None)

            if (
                dom == "sensor"
                and dc in ("temperature", "humidity")
                and st not in ("unavailable", "unknown")
                and not any(sub in eid for sub in SKIP_FLATLINE_SUBSTRINGS)
                and elapsed_updated >= self.flatline_seconds
            ):
                try:
                    float(st)
                except ValueError:
                    continue
                key = ("sensor_flatlined", eid)
                active_keys.add(key)
                if self._should_emit(key, now):
                    events.append(
                        SemanticEvent(
                            timestamp=now,
                            entity_id=eid,
                            friendly_name=entity.friendly_name,
                            kind="sensor_flatlined",
                            old_state=st,
                            new_state=st,
                            detail=f"unchanged at {st}{entity.unit} for {elapsed_updated / 3600:.1f} h",
                            urgent=False,
                            aliases=entity.aliases,
                        )
                    )

        # Clear cooldowns for conditions that have resolved so future occurrences fire promptly.
        for key in list(self._last_emitted):
            if key not in active_keys:
                del self._last_emitted[key]

        return events

    def _should_emit(self, key: tuple[str, str], now: float) -> bool:
        prev = self._last_emitted.get(key)
        if prev is not None and now - prev < self.repeat_cooldown_seconds:
            return False
        self._last_emitted[key] = now
        return True
