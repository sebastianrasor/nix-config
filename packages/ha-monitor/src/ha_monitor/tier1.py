"""Tier-1 local semantic watcher backed by llama.cpp OpenAI-compatible HTTP API."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
import json
from pathlib import Path
import re
from typing import Any
import urllib.request

from ha_monitor.filter import SemanticEvent

VALID_ACTIONS = frozenset({"ignore", "log_watch", "escalate"})

TIER1_JSON_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "reason": {"type": "string"},
        "action": {
            "type": "string",
            "enum": ["ignore", "log_watch", "escalate"],
        },
        "note": {"type": "string"},
        "entities_of_interest": {
            "type": "array",
            "maxItems": 8,
            "items": {"type": "string"},
        },
    },
    "required": ["reason", "action", "note", "entities_of_interest"],
    "additionalProperties": False,
}

SYSTEM_PROMPT_HEADER = """You are Tier 1 of a two-tier Home Assistant anomaly monitor running continuously on local hardware.
Your job is to inspect every meaningful episode of state changes in context and decide:
- "ignore": routine, expected household activity matching the baseline and current context.
- "log_watch": mildly unusual or worth remembering in the daily audit, but NOT urgent enough to investigate now.
- "escalate": genuinely anomalous, contradictory, unexplained fault, safety concern, or unusual cross-domain pattern that warrants immediate Tier-2 investigation using HA history/logs.

Guidelines:
- First write a concise `reason` comparing the episode events against the Home Baseline below, the Climate `hvac_action` context (including `stopped_heating`/`stopped_cooling`), and "Recently Cleared by Tier-2". Events may include `[aka: ...]` tags showing entity registry circuit/breaker or room aliases. Next choose `action`, write a concise `note`, and list up to 8 key entity IDs present in the episode in `entities_of_interest`.
- 24/7 automatic, thermostatic, and scheduled systems are NORMAL in ALL sleep states (`Awake`, `Asleep`, `Night Wake`, `Waking`) and occupancy states — always choose "ignore" for them:
  - Fridge compressor/defrost cycles (CT Clamp 4 / kitchen fridge, CT Clamp 11 / bedroom 2 mini fridge, and their plugs/outlets).
  - HVAC furnace/blower ignition, heating, cooling, and post-heat blower purge cycles aligned with `climate.hallway_2_thermostat` (`hvac_action=heating`/`cooling` or `stopped_heating`/`stopped_cooling`).
  - Closet 1 homelab rack continuous draw and brief compute spikes (CT Clamp 10 / outlet).
  - Scheduled cat feeder (`switch.bedroom_2_pet_outlet_cat_feeder` turning on for ~9s at odd hours 03:00–17:00), dusk/dawn porch lights, and night-wake dim bedroom/bathroom lights following bed exit.
  - Garage Power Monitor (Emporia Vue 3) branch-to-phase-to-total rollups and ~8–10s staggered updates, brief documented ESPHome/BLE/webOS/MQTT reconnect blips, and indoor pet/in-bed motion while home.
- For 24/7 automatic, thermostatic, or scheduled systems (fridges, HVAC, homelab rack, cat feeder, porch lights, sensor reconnect blips), cite ONLY the matching 24/7 pattern — NEVER tie them to `sleep_state`, time of day, or whether the resident is awake or asleep. Only cite `sleep_state`, time of day, or occupancy when human presence actually matters (doors/locks, lights, TV/PS5, cooking, laundry).
  - Good 24/7 reason: "CT Clamp 4 power jump matches routine 24/7 Kitchen Bosch Fridge cycling."
  - Good human-driven reason: "Living room lights and media power match routine awake activity."
- Daytime resident-driven appliance power changes, lighting, and brief interior garage-entry door (`hallway_1`) trips while home and awake are routine — use "ignore" or "log_watch" instead of "escalate".
- Prefer "log_watch" over "escalate" for mildly unfamiliar non-safety changes while the resident is home and awake.
- DO escalate genuine anomalies: exterior doors/locks/garage opening while `Asleep` or away, unexplained non-thermostatic high-power loads while `Asleep` or away (e.g., microwave/oven/washer/unknown >500W circuit), unexpected leaks/smoke/gas/alarm faults, unexpected sustained `unavailable` on critical devices (not baseline-documented brief reconnect blips), stuck/runaway appliances, flatlined sensors not exempted in the baseline, or unexplained multi-room anomalies.
- Keep `reason` and `note` concise (one sentence each). Return strictly valid JSON matching the schema.

## Home Baseline
"""


@dataclass(frozen=True)
class Tier1Verdict:
    action: str
    reason: str
    note: str
    entities_of_interest: list[str]
    raw_content: str = ""


def _extract_json_object(text: str) -> dict[str, Any] | None:
    stripped = text.strip()
    if not stripped:
        return None
    try:
        parsed = json.loads(stripped)
        if isinstance(parsed, dict):
            return parsed
    except json.JSONDecodeError:
        pass

    fence_match = re.search(r"```(?:json)?\s*(\{.*?\})\s*```", stripped, re.DOTALL)
    if fence_match:
        try:
            parsed = json.loads(fence_match.group(1))
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass

    start = stripped.find("{")
    end = stripped.rfind("}")
    if start != -1 and end > start:
        try:
            parsed = json.loads(stripped[start : end + 1])
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass
    return None


def _default_post_json(url: str, payload: dict[str, Any], timeout: float) -> dict[str, Any]:
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _format_aliases(
    friendly_name: str,
    aliases: tuple[str, ...],
    max_chars: int = 120,
) -> str:
    if not aliases:
        return ""
    strip_suffix = ""
    if friendly_name.endswith(" Power"):
        strip_suffix = " Power"
    elif friendly_name.endswith(" Daily Energy"):
        strip_suffix = " Daily Energy"
    fn_lower = friendly_name.lower()
    kept: list[str] = []
    kept_lower: list[str] = []
    for raw in aliases:
        candidate = raw.strip()
        if strip_suffix and candidate.endswith(strip_suffix) and len(candidate) > len(strip_suffix):
            candidate = candidate[: -len(strip_suffix)].strip()
        if not candidate:
            continue
        cand_lower = candidate.lower()
        if cand_lower in fn_lower:
            continue
        if any(cand_lower in prev for prev in kept_lower):
            continue
        if kept and len("; ".join(kept + [candidate])) > max_chars:
            continue
        kept.append(candidate)
        kept_lower.append(cand_lower)
    return "; ".join(kept)


def format_episode(events: list[SemanticEvent]) -> str:
    lines = []
    for ev in events:
        ts_str = datetime.fromtimestamp(ev.timestamp).astimezone().strftime("%H:%M:%S")
        tag = " [URGENT]" if ev.urgent else ""
        alias_str = _format_aliases(ev.friendly_name, ev.aliases)
        alias_part = f" [aka: {alias_str}]" if alias_str else ""
        if ev.kind == "state_change":
            lines.append(
                f"- {ts_str}{tag} {ev.friendly_name}{alias_part} ({ev.entity_id}): {ev.detail}"
            )
        else:
            lines.append(
                f"- {ts_str}{tag} [{ev.kind}] {ev.friendly_name}{alias_part} ({ev.entity_id}): {ev.detail}"
            )
    return "\n".join(lines)


class Tier1Watcher:
    """Calls local llama-server with a KV-cache-friendly stable system prompt."""

    def __init__(
        self,
        llama_url: str,
        baseline_file: Path,
        timeout_seconds: float = 45.0,
        post_fn: Callable[[str, dict[str, Any], float], dict[str, Any]] | None = None,
    ) -> None:
        self.endpoint = llama_url.rstrip("/") + "/v1/chat/completions"
        self.baseline_file = baseline_file
        self.timeout_seconds = timeout_seconds
        self._post_fn = post_fn or _default_post_json
        self._cached_mtime_ns: int | None = None
        self._cached_baseline: str = "(No home baseline file found yet.)"

    def load_baseline(self) -> str:
        try:
            stat = self.baseline_file.stat()
        except OSError:
            return self._cached_baseline
        if self._cached_mtime_ns != stat.st_mtime_ns:
            self._cached_baseline = self.baseline_file.read_text(encoding="utf-8").strip()
            self._cached_mtime_ns = stat.st_mtime_ns
        return self._cached_baseline

    def build_payload(
        self,
        events: list[SemanticEvent],
        context_summary: str,
        recent_episodes: list[str],
        active_alerts: list[str],
        recent_clearances: list[str] | None = None,
    ) -> dict[str, Any]:
        system_content = SYSTEM_PROMPT_HEADER + self.load_baseline()
        recent_block = (
            "\n".join(f"- {item}" for item in recent_episodes)
            if recent_episodes
            else "(none)"
        )
        cleared_block = (
            "\n".join(f"- {item}" for item in recent_clearances)
            if recent_clearances
            else "(none)"
        )
        alerts_block = ", ".join(active_alerts) if active_alerts else "none"
        user_content = (
            f"## Current Home Snapshot\n{context_summary}\n\n"
            f"## Active Alerts\n{alerts_block}\n\n"
            f"## Recently Cleared by Tier-2 (Do Not Re-Escalate)\n{cleared_block}\n\n"
            f"## Recent Episode Summaries\n{recent_block}\n\n"
            f"## Current Episode ({len(events)} events)\n{format_episode(events)}"
        )
        return {
            "model": "local",
            "messages": [
                {"role": "system", "content": system_content},
                {"role": "user", "content": user_content},
            ],
            "temperature": 0.2,
            "max_tokens": 450,
            "chat_template_kwargs": {"enable_thinking": False},
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "tier1_verdict",
                    "strict": True,
                    "schema": TIER1_JSON_SCHEMA,
                },
            },
        }

    def parse_response(self, body: dict[str, Any]) -> Tier1Verdict:
        content = ""
        try:
            choices = body.get("choices") or []
            message = choices[0]["message"]
            content = str(message.get("content") or "")
        except (IndexError, KeyError, TypeError):
            return Tier1Verdict(
                action="log_watch",
                reason="Malformed llama-server response envelope",
                note=str(body)[:240],
                entities_of_interest=[],
                raw_content=content,
            )

        parsed = _extract_json_object(content)
        if parsed is None:
            return Tier1Verdict(
                action="log_watch",
                reason="Failed to parse JSON verdict from Tier 1",
                note=content[:240],
                entities_of_interest=[],
                raw_content=content,
            )

        action = str(parsed.get("action", "log_watch")).strip().lower()
        if action not in VALID_ACTIONS:
            action = "log_watch"
        entities = parsed.get("entities_of_interest")
        if not isinstance(entities, list):
            entities = []
        return Tier1Verdict(
            action=action,
            reason=str(parsed.get("reason", "")).strip(),
            note=str(parsed.get("note", "")).strip(),
            entities_of_interest=[str(e) for e in entities],
            raw_content=content,
        )

    def evaluate(
        self,
        events: list[SemanticEvent],
        context_summary: str,
        recent_episodes: list[str],
        active_alerts: list[str],
        recent_clearances: list[str] | None = None,
    ) -> Tier1Verdict:
        payload = self.build_payload(
            events=events,
            context_summary=context_summary,
            recent_episodes=recent_episodes,
            active_alerts=active_alerts,
            recent_clearances=recent_clearances,
        )
        body = self._post_fn(self.endpoint, payload, self.timeout_seconds)
        return self.parse_response(body)
