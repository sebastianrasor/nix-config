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
        "action": {
            "type": "string",
            "enum": ["ignore", "log_watch", "escalate"],
        },
        "reason": {"type": "string"},
        "note": {"type": "string"},
        "entities_of_interest": {
            "type": "array",
            "items": {"type": "string"},
        },
    },
    "required": ["action", "reason", "note", "entities_of_interest"],
    "additionalProperties": False,
}

SYSTEM_PROMPT_HEADER = """You are Tier 1 of a two-tier Home Assistant anomaly monitor running continuously on local hardware.
Your job is to inspect every meaningful episode of state changes in context and decide:
- "ignore": routine, expected household activity matching the baseline and current context.
- "log_watch": mildly unusual or worth remembering in the daily audit, but NOT urgent enough to investigate now.
- "escalate": genuinely anomalous, contradictory, unexplained fault, safety concern, or unusual cross-domain pattern that warrants immediate Tier-2 investigation using HA history/logs.

Guidelines:
- Use common sense about home physics, occupancy, time of day, appliances, and HVAC.
- Do not escalate things already explained by the home baseline below or listed under "Recently Cleared by Tier-2".
- Do not escalate routine daytime motion, normal fridge compressor cycles, or normal kitchen/laundry appliance power spikes, drops, or thermostat cycling (~1000-2000W on/off steps) while the resident is home and awake — use "ignore" or "log_watch" instead.
- Prefer "log_watch" over "escalate" for mildly unfamiliar non-safety power changes while the resident is home and awake.
- DO escalate contradictions (e.g., exterior door/garage opening or high power draw while away or asleep), unexpected leaks/faults/unavailable critical devices, stuck/runaway appliances, flatlined sensors, or unexplained multi-room anomalies.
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


def format_episode(events: list[SemanticEvent]) -> str:
    lines = []
    for ev in events:
        ts_str = datetime.fromtimestamp(ev.timestamp).astimezone().strftime("%H:%M:%S")
        tag = " [URGENT]" if ev.urgent else ""
        if ev.kind == "state_change":
            lines.append(
                f"- {ts_str}{tag} {ev.friendly_name} ({ev.entity_id}): {ev.detail}"
            )
        else:
            lines.append(
                f"- {ts_str}{tag} [{ev.kind}] {ev.friendly_name} ({ev.entity_id}): {ev.detail}"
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
            "max_tokens": 300,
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
