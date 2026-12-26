"""Alert cooldown tracking, journal persistence, baseline suggestions, and webhook delivery."""

from __future__ import annotations

from collections.abc import Callable
import json
import os
from pathlib import Path
from typing import Any
import urllib.request

from ha_monitor.tier2 import Tier2Verdict

SEVERITY_RANK = {
    "none": 0,
    "info": 1,
    "warning": 2,
    "critical": 3,
}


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
        cooldown_seconds: float = 21600.0,
        journal_max_bytes: int = 5 * 1024 * 1024,
        webhook_timeout_seconds: float = 15.0,
        post_fn: Callable[[str, dict[str, Any], float], int] | None = None,
    ) -> None:
        self.state_file = state_file
        self.journal_file = journal_file
        self.suggested_notes_file = suggested_notes_file
        self.webhook_url_file = webhook_url_file
        self.cooldown_seconds = cooldown_seconds
        self.journal_max_bytes = journal_max_bytes
        self.webhook_timeout_seconds = webhook_timeout_seconds
        self._post_fn = post_fn or _default_post_webhook
        self._state: dict[str, Any] = self._load_state()

    def _load_state(self) -> dict[str, Any]:
        if not self.state_file.is_file():
            return {"active_alerts": {}}
        try:
            data = json.loads(self.state_file.read_text(encoding="utf-8"))
            if isinstance(data, dict) and isinstance(data.get("active_alerts"), dict):
                return data
        except (OSError, json.JSONDecodeError):
            pass
        return {"active_alerts": {}}

    def _save_state(self) -> None:
        self.state_file.parent.mkdir(parents=True, exist_ok=True)
        tmp_path = self.state_file.with_suffix(".json.tmp")
        tmp_path.write_text(
            json.dumps(self._state, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        os.replace(tmp_path, self.state_file)

    def active_fingerprints(self, now: float) -> list[str]:
        alerts = self._state.get("active_alerts", {})
        return [
            fp
            for fp, entry in sorted(alerts.items())
            if now - float(entry.get("last_sent_ts", 0.0)) < self.cooldown_seconds
        ]

    def append_journal(self, entry: dict[str, Any]) -> None:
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
        if not self.journal_file.is_file():
            return ""
        lines = self.journal_file.read_text(encoding="utf-8").splitlines()
        return "\n".join(lines[-max_lines:])

    def record_baseline_note(self, note: str, fingerprint: str) -> bool:
        cleaned = " ".join(note.strip().split())
        if not cleaned:
            return False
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

    def should_notify(self, verdict: Tier2Verdict, now: float) -> bool:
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

    def dispatch(self, verdict: Tier2Verdict, now: float) -> bool:
        if verdict.suggested_baseline_note:
            self.record_baseline_note(verdict.suggested_baseline_note, verdict.fingerprint)

        if not self.should_notify(verdict, now):
            return False

        if not self.webhook_url_file.is_file():
            return False
        webhook_url = self.webhook_url_file.read_text(encoding="utf-8").strip()
        if not webhook_url:
            return False

        payload = {
            "fingerprint": verdict.fingerprint,
            "severity": verdict.severity,
            "title": verdict.title,
            "message": verdict.message,
            "evidence": verdict.evidence,
        }
        status = self._post_fn(webhook_url, payload, self.webhook_timeout_seconds)
        if 200 <= status < 300:
            self._state.setdefault("active_alerts", {})[verdict.fingerprint] = {
                "last_sent_ts": now,
                "severity": verdict.severity,
                "title": verdict.title,
                "summary": verdict.message[:240],
            }
            self._save_state()
            return True
        return False
