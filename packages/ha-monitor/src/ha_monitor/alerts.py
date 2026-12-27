"""Alert cooldown tracking, journal persistence, baseline suggestions, and webhook delivery."""

from __future__ import annotations

from collections.abc import Callable, Iterable
import json
import os
from pathlib import Path
import threading
from typing import Any
import urllib.request

from ha_monitor.filter import SemanticEvent
from ha_monitor.tier2 import Tier2Verdict

NEVER_SUPPRESS_DOMAINS = frozenset({"lock", "cover", "alarm_control_panel", "alert"})


class BenignClearanceTracker:
    """Tracks recent Tier-2 benign clearances to feed Tier-1 and stop repeat escalation storms."""

    def __init__(
        self,
        cooldown_seconds: float = 7200.0,
        context_ttl_seconds: float = 21600.0,
        max_notes: int = 6,
    ) -> None:
        self.cooldown_seconds = cooldown_seconds
        self.context_ttl_seconds = context_ttl_seconds
        self.max_notes = max_notes
        self._entity_cooldowns: dict[str, float] = {}
        self._notes: list[tuple[float, frozenset[str], str]] = []

    def _prune(self, now: float) -> None:
        self._entity_cooldowns = {
            eid: exp for eid, exp in self._entity_cooldowns.items() if exp > now
        }
        self._notes = [(exp, ents, note) for exp, ents, note in self._notes if exp > now]

    def record(self, entities: Iterable[str], note: str, now: float) -> None:
        self._prune(now)
        recorded_entities: set[str] = set()
        for eid in entities:
            clean_eid = eid.strip()
            if "." not in clean_eid:
                continue
            domain = clean_eid.split(".", 1)[0]
            if domain in NEVER_SUPPRESS_DOMAINS:
                continue
            self._entity_cooldowns[clean_eid] = now + self.cooldown_seconds
            recorded_entities.add(clean_eid)

        cleaned_note = " ".join(note.strip().split())
        if cleaned_note:
            ent_key = frozenset(recorded_entities)
            self._notes = [
                (exp, ents, n)
                for exp, ents, n in self._notes
                if n != cleaned_note and not (ent_key and ents == ent_key)
            ]
            self._notes.append((now + self.context_ttl_seconds, ent_key, cleaned_note))
            if len(self._notes) > self.max_notes:
                self._notes = self._notes[-self.max_notes :]

    def is_suppressed(
        self,
        events: list[SemanticEvent],
        entities_of_interest: list[str],
        now: float,
    ) -> bool:
        del entities_of_interest
        self._prune(now)
        if not events or any(ev.urgent for ev in events):
            return False

        event_entities = {ev.entity_id for ev in events if ev.entity_id}
        if not event_entities:
            return False
        if any(eid.split(".", 1)[0] in NEVER_SUPPRESS_DOMAINS for eid in event_entities):
            return False
        return all(eid in self._entity_cooldowns for eid in event_entities)

    def active_notes(self, now: float) -> list[str]:
        self._prune(now)
        return [note for _, _, note in self._notes]

SEVERITY_RANK = {
    "none": 0,
    "info": 1,
    "warning": 2,
    "critical": 3,
}

SAFE_REMEDIATION_SERVICES = frozenset(
    {
        "cover.close_cover",
        "lock.lock",
        "light.turn_off",
        "switch.turn_off",
        "fan.turn_off",
        "media_player.turn_off",
        "climate.turn_off",
        "vacuum.return_to_base",
    }
)

MAX_PROPOSED_ACTIONS = 2
MAX_ACTION_TITLE_LEN = 24


def _sanitize_token_segment(value: str, max_len: int = 80) -> str:
    cleaned = value.replace("|", "_").strip()
    cleaned = "_".join(cleaned.split())
    return cleaned[:max_len]


def build_notification_actions(
    verdict: Tier2Verdict,
    valid_entities: set[str] | None,
    now: float,
    ttl_seconds: float = 1800.0,
) -> list[dict[str, str]]:
    """Build validated HA mobile_app notification actions (max 2 safe actions + 1 learn button)."""
    actions: list[dict[str, str]] = []
    seen: set[tuple[str, str]] = set()
    expires_at = int(now + ttl_seconds)

    for proposed in verdict.proposed_actions:
        if len(actions) >= MAX_PROPOSED_ACTIONS:
            break
        service = proposed.service.strip()
        entity_id = proposed.entity_id.strip()
        if service not in SAFE_REMEDIATION_SERVICES:
            continue
        if not entity_id or "|" in entity_id or any(ch.isspace() for ch in entity_id):
            continue
        expected_domain = service.split(".", 1)[0]
        if not entity_id.startswith(f"{expected_domain}."):
            continue
        if valid_entities is not None and entity_id not in valid_entities:
            continue
        key = (service, entity_id)
        if key in seen:
            continue
        seen.add(key)

        title = " ".join(proposed.title.split())[:MAX_ACTION_TITLE_LEN].strip()
        if not title:
            title = service.replace("_", " ").title()[:MAX_ACTION_TITLE_LEN]
        actions.append(
            {
                "action": f"HAMON|{service}|{entity_id}|{expires_at}",
                "title": title,
            }
        )

    safe_fp = _sanitize_token_segment(verdict.fingerprint)
    if safe_fp and len(actions) < 3:
        actions.append(
            {
                "action": f"HAMON_LEARN|{safe_fp}",
                "title": "Normal (Learn)",
            }
        )
    return actions


def _default_post_webhook(url: str, payload: dict[str, Any], timeout: float) -> int:
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return int(resp.status)


class AlertManager:
    """Manages state.json cooldowns, journal.jsonl rotation, and webhook delivery."""

    def __init__(
        self,
        state_file: Path,
        journal_file: Path,
        suggested_notes_file: Path,
        webhook_url_file: Path,
        baseline_file: Path | None = None,
        cooldown_seconds: float = 21600.0,
        action_ttl_seconds: float = 1800.0,
        journal_max_bytes: int = 5 * 1024 * 1024,
        webhook_timeout_seconds: float = 15.0,
        post_fn: Callable[[str, dict[str, Any], float], int] | None = None,
    ) -> None:
        self.state_file = state_file
        self.journal_file = journal_file
        self.suggested_notes_file = suggested_notes_file
        self.webhook_url_file = webhook_url_file
        self.baseline_file = baseline_file
        self.cooldown_seconds = cooldown_seconds
        self.action_ttl_seconds = action_ttl_seconds
        self.journal_max_bytes = journal_max_bytes
        self.webhook_timeout_seconds = webhook_timeout_seconds
        self._post_fn = post_fn or _default_post_webhook
        self._lock = threading.Lock()
        self._state: dict[str, Any] = self._load_state()

    def _load_state(self) -> dict[str, Any]:
        if not self.state_file.is_file():
            return {"active_alerts": {}, "pending_baseline_notes": {}}
        try:
            data = json.loads(self.state_file.read_text(encoding="utf-8"))
            if isinstance(data, dict) and isinstance(data.get("active_alerts"), dict):
                if not isinstance(data.get("pending_baseline_notes"), dict):
                    data["pending_baseline_notes"] = {}
                return data
        except (OSError, json.JSONDecodeError):
            pass
        return {"active_alerts": {}, "pending_baseline_notes": {}}

    def _save_state(self) -> None:
        self.state_file.parent.mkdir(parents=True, exist_ok=True)
        tmp_path = self.state_file.with_suffix(".json.tmp")
        tmp_path.write_text(
            json.dumps(self._state, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        os.replace(tmp_path, self.state_file)

    def active_fingerprints(self, now: float) -> list[str]:
        with self._lock:
            alerts = self._state.get("active_alerts", {})
            return [
                fp
                for fp, entry in sorted(alerts.items())
                if now - float(entry.get("last_sent_ts", 0.0)) < self.cooldown_seconds
            ]

    def append_journal(self, entry: dict[str, Any]) -> None:
        with self._lock:
            self.journal_file.parent.mkdir(parents=True, exist_ok=True)
            if (
                self.journal_file.is_file()
                and self.journal_file.stat().st_size >= self.journal_max_bytes
            ):
                rotated = self.journal_file.with_suffix(".jsonl.1")
                os.replace(self.journal_file, rotated)
            with self.journal_file.open("a", encoding="utf-8") as handle:
                handle.write(json.dumps(entry, sort_keys=True) + "\n")

    def read_recent_journal(self, max_lines: int = 80) -> str:
        with self._lock:
            if not self.journal_file.is_file():
                return ""
            lines = self.journal_file.read_text(encoding="utf-8").splitlines()
            return "\n".join(lines[-max_lines:])

    def record_baseline_note(self, note: str, fingerprint: str) -> bool:
        cleaned = " ".join(note.strip().split())
        if not cleaned:
            return False
        with self._lock:
            self.suggested_notes_file.parent.mkdir(parents=True, exist_ok=True)
            existing = ""
            if self.suggested_notes_file.is_file():
                existing = self.suggested_notes_file.read_text(encoding="utf-8")
            if cleaned in existing:
                return False
            line = f"- `{fingerprint}`: {cleaned}\n"
            with self.suggested_notes_file.open("a", encoding="utf-8") as handle:
                if not existing:
                    handle.write("# Suggested Baseline Notes\n\n")
                handle.write(line)
            return True

    def read_suggested_notes(self) -> list[str]:
        with self._lock:
            if not self.suggested_notes_file.is_file():
                return []
            return [
                line.strip()
                for line in self.suggested_notes_file.read_text(encoding="utf-8").splitlines()
                if line.strip().startswith("- ")
            ]

    def last_reviewed_notes_hash(self) -> str:
        with self._lock:
            return str(self._state.get("last_reviewed_notes_hash", ""))

    def record_reviewed_notes_hash(self, digest: str) -> None:
        with self._lock:
            self._state["last_reviewed_notes_hash"] = digest
            self._save_state()

    def send_info_nudge(self, fingerprint: str, title: str, message: str) -> bool:
        if not self.webhook_url_file.is_file():
            return False
        webhook_url = self.webhook_url_file.read_text(encoding="utf-8").strip()
        if not webhook_url:
            return False
        payload = {
            "fingerprint": fingerprint,
            "severity": "info",
            "notify_info": True,
            "title": title,
            "message": message,
            "evidence": [],
            "actions": [],
        }
        status = self._post_fn(webhook_url, payload, self.webhook_timeout_seconds)
        return 200 <= status < 300

    def _should_notify_unlocked(self, verdict: Tier2Verdict, now: float) -> bool:
        if not verdict.alert or SEVERITY_RANK.get(verdict.severity, 0) <= 0:
            return False
        existing = self._state.get("active_alerts", {}).get(verdict.fingerprint)
        if not isinstance(existing, dict):
            return True
        prev_ts = float(existing.get("last_sent_ts", 0.0))
        prev_rank = SEVERITY_RANK.get(str(existing.get("severity", "none")), 0)
        new_rank = SEVERITY_RANK.get(verdict.severity, 0)
        if new_rank > prev_rank:
            return True
        return (now - prev_ts) >= self.cooldown_seconds

    def should_notify(self, verdict: Tier2Verdict, now: float) -> bool:
        with self._lock:
            return self._should_notify_unlocked(verdict, now)

    def apply_learned_baseline(self, fingerprint: str) -> str | None:
        """Promote a fingerprint's saved baseline note into home-baseline.md."""
        if self.baseline_file is None:
            return None
        safe_fp = _sanitize_token_segment(fingerprint)
        if not safe_fp:
            return None

        with self._lock:
            pending = self._state.setdefault("pending_baseline_notes", {})
            active = self._state.setdefault("active_alerts", {})

            note = str(pending.get(safe_fp, "")).strip()
            if not note:
                entry = active.get(safe_fp) or active.get(fingerprint)
                if isinstance(entry, dict):
                    note = str(entry.get("suggested_baseline_note", "")).strip()
                    if not note:
                        title = str(entry.get("title", "")).strip()
                        summary = str(entry.get("summary", "")).strip()
                        note = f"{title}: {summary}" if title and summary else (title or summary)
            cleaned = " ".join(note.split())
            if not cleaned:
                return None

            self.baseline_file.parent.mkdir(parents=True, exist_ok=True)
            existing = ""
            if self.baseline_file.is_file():
                existing = self.baseline_file.read_text(encoding="utf-8")
            if cleaned not in existing:
                header = "## Learned Patterns"
                with self.baseline_file.open("a", encoding="utf-8") as handle:
                    if existing and not existing.endswith("\n"):
                        handle.write("\n")
                    if header not in existing:
                        handle.write(f"\n{header}\n")
                    handle.write(f"- `{safe_fp}`: {cleaned}\n")

            active.pop(safe_fp, None)
            active.pop(fingerprint, None)
            pending.pop(safe_fp, None)
            self._save_state()
            return cleaned

    def dispatch(
        self,
        verdict: Tier2Verdict,
        now: float,
        valid_entities: set[str] | None = None,
    ) -> bool:
        if verdict.suggested_baseline_note:
            self.record_baseline_note(verdict.suggested_baseline_note, verdict.fingerprint)

        if not self.should_notify(verdict, now):
            return False

        if not self.webhook_url_file.is_file():
            return False
        webhook_url = self.webhook_url_file.read_text(encoding="utf-8").strip()
        if not webhook_url:
            return False

        actions = build_notification_actions(
            verdict=verdict,
            valid_entities=valid_entities,
            now=now,
            ttl_seconds=self.action_ttl_seconds,
        )
        payload = {
            "fingerprint": verdict.fingerprint,
            "severity": verdict.severity,
            "title": verdict.title,
            "message": verdict.message,
            "evidence": verdict.evidence,
            "actions": actions,
        }
        status = self._post_fn(webhook_url, payload, self.webhook_timeout_seconds)
        if 200 <= status < 300:
            safe_fp = _sanitize_token_segment(verdict.fingerprint)
            learned_note = verdict.suggested_baseline_note.strip() or (
                f"{verdict.title}: {verdict.message[:160]}".strip(": ")
            )
            with self._lock:
                self._state.setdefault("active_alerts", {})[verdict.fingerprint] = {
                    "last_sent_ts": now,
                    "severity": verdict.severity,
                    "title": verdict.title,
                    "summary": verdict.message[:240],
                    "suggested_baseline_note": learned_note,
                }
                if safe_fp and learned_note:
                    self._state.setdefault("pending_baseline_notes", {})[safe_fp] = learned_note
                self._save_state()
            return True
        return False
