"""In-memory shadow state tracking Home Assistant subscribe_entities diffs."""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
import time
from typing import Any


@dataclass
class EntityState:
    entity_id: str
    state: str
    attributes: dict[str, Any] = field(default_factory=dict)
    last_changed: float = 0.0
    last_updated: float = 0.0
    aliases: tuple[str, ...] = ()

    @property
    def domain(self) -> str:
        return self.entity_id.split(".", 1)[0]

    @property
    def friendly_name(self) -> str:
        name = self.attributes.get("friendly_name")
        return str(name) if name else self.entity_id

    @property
    def device_class(self) -> str:
        dc = self.attributes.get("device_class")
        return str(dc) if dc else ""

    @property
    def unit(self) -> str:
        unit = self.attributes.get("unit_of_measurement")
        return str(unit) if unit else ""


@dataclass(frozen=True)
class StateChange:
    entity_id: str
    old_state: str | None
    new_state: str
    entity: EntityState
    added: bool
    timestamp: float
    attribute: str = ""


def _as_float(value: Any, fallback: float) -> float:
    if isinstance(value, (int, float)):
        return float(value)
    return fallback


def _short_label(entity_id: str, strip_suffixes: tuple[str, ...] = ()) -> str:
    """Return a compact, unambiguous area-preserving label derived from entity_id."""
    obj_id = entity_id.split(".", 1)[1] if "." in entity_id else entity_id
    for suffix in strip_suffixes:
        if obj_id.endswith(suffix) and len(obj_id) > len(suffix):
            return obj_id[: -len(suffix)]
    return obj_id


def _compact_primary_alias(
    aliases: tuple[str, ...],
    strip_suffixes: tuple[str, ...] = (),
    max_len: int = 48,
) -> str:
    if not aliases:
        return ""
    text = aliases[0].strip()
    for suffix in strip_suffixes:
        if text.endswith(suffix) and len(text) > len(suffix):
            text = text[: -len(suffix)].rstrip()
            break
    if len(text) > max_len:
        return text[: max_len - 3].rstrip() + "..."
    return text


class ShadowState:
    """Maintains a live mirror of Home Assistant entities from compressed diffs."""

    def __init__(self) -> None:
        self.entities: dict[str, EntityState] = {}
        self.entity_aliases: dict[str, tuple[str, ...]] = {}
        self._hvac_last_active: dict[str, tuple[str, float]] = {}

    def reset(self) -> None:
        self.entities.clear()
        self._hvac_last_active.clear()

    def set_aliases(self, aliases: dict[str, tuple[str, ...]]) -> None:
        """Replace known entity registry aliases and update existing entities in place."""
        self.entity_aliases = dict(aliases)
        for eid, entity in self.entities.items():
            entity.aliases = self.entity_aliases.get(eid, ())

    def apply_event(
        self, event: dict[str, Any], now: float | None = None
    ) -> list[StateChange]:
        ts = time.time() if now is None else now
        changes: list[StateChange] = []

        added = event.get("a")
        if isinstance(added, dict):
            for entity_id, raw in added.items():
                if not isinstance(raw, dict):
                    continue
                lc = _as_float(raw.get("lc"), ts)
                lu = _as_float(raw.get("lu"), lc)
                attrs = raw.get("a")
                entity = EntityState(
                    entity_id=entity_id,
                    state=str(raw.get("s", "")),
                    attributes=dict(attrs) if isinstance(attrs, dict) else {},
                    last_changed=lc,
                    last_updated=lu,
                    aliases=self.entity_aliases.get(entity_id, ()),
                )
                self.entities[entity_id] = entity
                changes.append(
                    StateChange(
                        entity_id=entity_id,
                        old_state=None,
                        new_state=entity.state,
                        entity=entity,
                        added=True,
                        timestamp=lu,
                    )
                )

        changed = event.get("c")
        if isinstance(changed, dict):
            for entity_id, diff in changed.items():
                if not isinstance(diff, dict):
                    continue
                existing = self.entities.get(entity_id)
                old_state = existing.state if existing else None
                prev_attrs = existing.attributes if existing else {}
                attrs = dict(prev_attrs)
                prev_lc = existing.last_changed if existing else ts
                prev_lu = existing.last_updated if existing else ts

                plus = diff.get("+")
                new_state = old_state if old_state is not None else ""
                new_lc = prev_lc
                new_lu = prev_lu
                if isinstance(plus, dict):
                    if "s" in plus:
                        new_state = str(plus["s"])
                    plus_attrs = plus.get("a")
                    if isinstance(plus_attrs, dict):
                        attrs.update(plus_attrs)
                    if "lc" in plus:
                        new_lc = _as_float(plus["lc"], prev_lc)
                    if "lu" in plus:
                        new_lu = _as_float(plus["lu"], new_lc if "lc" in plus else ts)
                    elif "lc" in plus:
                        new_lc = _as_float(plus["lc"], ts)
                        new_lu = new_lc
                    elif "s" in plus and new_state != old_state:
                        new_lc = ts
                        new_lu = ts
                    elif isinstance(plus_attrs, dict) and plus_attrs:
                        new_lu = ts

                minus = diff.get("-")
                removed_attrs: list[str] = []
                if isinstance(minus, dict):
                    raw_removed = minus.get("a")
                    if isinstance(raw_removed, list):
                        removed_attrs = [str(k) for k in raw_removed]
                elif isinstance(minus, list):
                    removed_attrs = [str(k) for k in minus]
                for key in removed_attrs:
                    attrs.pop(key, None)

                entity = EntityState(
                    entity_id=entity_id,
                    state=new_state,
                    attributes=attrs,
                    last_changed=new_lc,
                    last_updated=new_lu,
                    aliases=self.entity_aliases.get(entity_id, ()),
                )
                self.entities[entity_id] = entity
                if old_state != new_state:
                    changes.append(
                        StateChange(
                            entity_id=entity_id,
                            old_state=old_state,
                            new_state=new_state,
                            entity=entity,
                            added=existing is None,
                            timestamp=new_lu,
                        )
                    )
                if entity.domain == "climate" and existing is not None:
                    old_action = str(prev_attrs.get("hvac_action") or "").strip()
                    new_action = str(attrs.get("hvac_action") or "").strip()
                    if old_action != new_action and (old_action or new_action):
                        if (
                            old_action in ("heating", "cooling")
                            and new_action not in ("heating", "cooling")
                        ):
                            self._hvac_last_active[entity_id] = (old_action, new_lu)
                        elif new_action in ("heating", "cooling"):
                            self._hvac_last_active.pop(entity_id, None)
                        changes.append(
                            StateChange(
                                entity_id=entity_id,
                                old_state=old_action or "unknown",
                                new_state=new_action or "unknown",
                                entity=entity,
                                added=False,
                                timestamp=new_lu,
                                attribute="hvac_action",
                            )
                        )
                    old_fan = str(prev_attrs.get("fan_mode") or "").strip()
                    new_fan = str(attrs.get("fan_mode") or "").strip()
                    if old_fan != new_fan and (old_fan or new_fan):
                        changes.append(
                            StateChange(
                                entity_id=entity_id,
                                old_state=old_fan or "unknown",
                                new_state=new_fan or "unknown",
                                entity=entity,
                                added=False,
                                timestamp=new_lu,
                                attribute="fan_mode",
                            )
                        )

        removed = event.get("r")
        if isinstance(removed, list):
            for entity_id in removed:
                key = str(entity_id)
                self.entities.pop(key, None)
                self._hvac_last_active.pop(key, None)

        return changes

    def household_context(self) -> dict[str, Any]:
        persons = {
            eid: e.state
            for eid, e in self.entities.items()
            if e.domain == "person"
        }
        sleep_entity = self.entities.get("input_select.sleep_state")
        alarm_states = {
            eid: e.state
            for eid, e in self.entities.items()
            if e.domain == "alarm_control_panel"
        }
        climate_actions = {
            eid: str(e.attributes.get("hvac_action") or "")
            for eid, e in self.entities.items()
            if e.domain == "climate"
        }
        return {
            "persons": persons,
            "sleep_state": sleep_entity.state if sleep_entity else "unknown",
            "alarms": alarm_states,
            "climate_actions": climate_actions,
        }

    def build_context_summary(self, now: float) -> str:
        dt = datetime.fromtimestamp(now).astimezone()
        lines = [f"Time: {dt.strftime('%Y-%m-%d %H:%M:%S %Z (%A)')}"]

        ctx = self.household_context()
        persons_str = ", ".join(
            f"{eid.split('.', 1)[1]}={st}" for eid, st in sorted(ctx["persons"].items())
        ) or "none"
        alarms_str = ", ".join(
            f"{eid.split('.', 1)[1]}={st}" for eid, st in sorted(ctx["alarms"].items())
        ) or "none"
        lines.append(
            f"Household: {persons_str} | sleep_state={ctx['sleep_state']} | alarm={alarms_str}"
        )

        climate_parts = []
        for eid, e in sorted(self.entities.items()):
            if e.domain == "climate":
                cur = e.attributes.get("current_temperature")
                action = str(e.attributes.get("hvac_action") or "")
                fan_mode = str(e.attributes.get("fan_mode") or "")
                low = e.attributes.get("target_temp_low")
                high = e.attributes.get("target_temp_high")
                target = e.attributes.get("temperature")
                if low is not None and high is not None:
                    sp = f"{low}-{high}"
                elif target is not None:
                    sp = str(target)
                else:
                    sp = "?"
                details = [f"cur={cur}", f"sp={sp}", f"hvac_action={action}"]
                if fan_mode not in ("", "off"):
                    details.append(f"fan={fan_mode}")
                if action not in ("heating", "cooling"):
                    last_active = self._hvac_last_active.get(eid)
                    if last_active is not None:
                        prev_act, ended_ts = last_active
                        ago = int(now - ended_ts)
                        if 0 <= ago <= 300:
                            details.append(f"stopped_{prev_act}={ago}s_ago")
                climate_parts.append(
                    f"{_short_label(eid)}={e.state}({', '.join(details)})"
                )
        if climate_parts:
            lines.append("Climate: " + "; ".join(climate_parts))

        open_items = []
        unlocked = []
        active_alerts = []
        running = []
        unavailable = []
        temps = []
        power_readings: list[tuple[float, str]] = []

        for eid, e in sorted(self.entities.items()):
            dom = e.domain
            st = e.state
            dc = e.device_class

            if st in ("unavailable", "unknown") and dom in (
                "binary_sensor",
                "lock",
                "cover",
                "climate",
                "vacuum",
                "alarm_control_panel",
                "sensor",
            ):
                if dc in ("temperature", "humidity", "power") or dom != "sensor":
                    if not eid.endswith(("_battery", "_voltage", "_current")):
                        unavailable.append(eid)

            if dom == "binary_sensor" and st == "on":
                if "_bypassable" in eid or "_fast" in eid:
                    continue
                if dc in ("door", "window", "garage_door") or eid.endswith(
                    ("_fridge_door", "_freezer_door")
                ):
                    open_items.append(_short_label(eid))
                elif dc in ("moisture", "smoke", "gas", "problem", "safety", "tamper"):
                    active_alerts.append(f"{_short_label(eid)}=on")
            elif dom == "cover" and st not in ("closed", "unavailable", "unknown"):
                if not eid.endswith("_desk"):
                    open_items.append(f"{_short_label(eid)}({st})")
            elif dom == "lock" and st not in ("locked", "unavailable", "unknown"):
                unlocked.append(f"{_short_label(eid)}({st})")
            elif dom == "alert" and st not in ("idle", "off", "unavailable", "unknown"):
                active_alerts.append(f"{_short_label(eid)}={st}")
            elif dom == "vacuum" and st not in ("docked", "unavailable", "unknown"):
                running.append(f"{_short_label(eid)}={st}")
            elif dom == "input_boolean" and st == "on" and eid.endswith("_running"):
                running.append(_short_label(eid))
            elif dom == "fan" and st == "on":
                running.append(_short_label(eid))
            elif dom == "media_player" and st in ("playing", "on"):
                running.append(f"{_short_label(eid)}={st}")
            elif dom == "sensor":
                if dc == "temperature" and "_battery" not in eid:
                    if not any(
                        skip in eid
                        for skip in (
                            "dew_point",
                            "heat_index",
                            "wind_chill",
                            "apparent_temperature",
                        )
                    ):
                        try:
                            val = float(st)
                            label = _short_label(
                                eid,
                                (
                                    "_climate_sensor_temperature",
                                    "_temp_hmd_sensor_temperature",
                                    "_temperature",
                                ),
                            )
                            temps.append(f"{label}={val:.1f}{e.unit}")
                        except ValueError:
                            pass
                elif dc == "power" and "_dimmer_power" not in eid and "_opposite_phase_power" not in eid:
                    try:
                        watts = float(st)
                        if watts >= 10.0:
                            label = _short_label(eid, ("_power_top", "_power"))
                            primary = _compact_primary_alias(e.aliases, (" Power",))
                            display = f"{label}({primary})" if primary else label
                            power_readings.append((watts, f"{display}={watts:.0f}W"))
                    except ValueError:
                        pass

        if open_items:
            lines.append("Open: " + ", ".join(open_items[:12]))
        if unlocked:
            lines.append("Unlocked: " + ", ".join(unlocked))
        if active_alerts:
            lines.append("Active faults/alerts: " + ", ".join(active_alerts[:12]))
        if running:
            lines.append("Active devices: " + ", ".join(running[:12]))
        if temps:
            lines.append("Temps: " + ", ".join(temps[:16]))
        if power_readings:
            power_readings.sort(key=lambda item: item[0], reverse=True)
            lines.append("Top power: " + ", ".join(item[1] for item in power_readings[:12]))
        if unavailable:
            preview = ", ".join(unavailable[:8])
            suffix = f" (+{len(unavailable) - 8} more)" if len(unavailable) > 8 else ""
            lines.append(f"Unavailable({len(unavailable)}): {preview}{suffix}")

        return "\n".join(lines)
