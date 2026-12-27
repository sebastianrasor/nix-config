"""Unit tests for daemon Tier-2 decoupling, flush-time snapshots, and in-flight deduplication."""

from __future__ import annotations

import asyncio
from collections import deque
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

from ha_monitor.alerts import AlertManager, BenignClearanceTracker
from ha_monitor.config import MonitorConfig
from ha_monitor.daemon import _process_episode, run_audit
from ha_monitor.filter import SemanticEvent
from ha_monitor.state import EntityState, ShadowState
from ha_monitor.tier1 import Tier1Verdict
from ha_monitor.tier2 import Tier2Verdict


def _make_config(root: Path) -> MonitorConfig:
    return MonitorConfig(
        ha_base_url="https://ha.invalid",
        llama_url="http://127.0.0.1:11435",
        monitor_dir=root,
        ha_token_file=root / "secrets" / "ha-token",
        notify_webhook_url_file=root / "secrets" / "notify-webhook-url",
        global_mcp_config_file=root / "mcp_config.json",
    )


class _StubTier1:
    def __init__(self, verdict: Tier1Verdict) -> None:
        self.verdict = verdict
        self.seen_contexts: list[str] = []

    def evaluate(
        self,
        events: list[SemanticEvent],
        context_summary: str,
        recent_episodes: list[str],
        active_alerts: list[str],
        recent_clearances: list[str] | None = None,
    ) -> Tier1Verdict:
        del events, recent_episodes, active_alerts, recent_clearances
        self.seen_contexts.append(context_summary)
        return self.verdict


class _BlockingTier2:
    def __init__(self) -> None:
        self.started = threading.Event()
        self.release = threading.Event()
        self.calls: list[str] = []

    def investigate_escalation(
        self,
        events: list[SemanticEvent],
        context_summary: str,
        tier1_verdict: Tier1Verdict,
        recent_episodes: list[str],
    ) -> Tier2Verdict:
        del events, tier1_verdict, recent_episodes
        self.calls.append(context_summary)
        self.started.set()
        self.release.wait(timeout=5.0)
        return Tier2Verdict(
            alert=False,
            severity="none",
            fingerprint="benign_test",
            title="Benign test",
            message="Cleared.",
            evidence=[],
            suggested_baseline_note="Benign test note",
        )


class DaemonTest(unittest.IsolatedAsyncioTestCase):
    async def test_flush_snapshot_nonblocking_tier2_and_inflight_dedup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cfg = _make_config(root)
            shadow = ShadowState()
            shadow.entities["sensor.garage_power_monitor_ct_clamp_11_power"] = EntityState(
                entity_id="sensor.garage_power_monitor_ct_clamp_11_power",
                state="60.0",
            )
            t1_verdict = Tier1Verdict(
                action="escalate",
                reason="Test escalation",
                note="Investigate",
                entities_of_interest=["sensor.garage_power_monitor_ct_clamp_11_power"],
            )
            tier1 = _StubTier1(t1_verdict)
            tier2 = _BlockingTier2()
            alerts = AlertManager(
                state_file=cfg.state_file,
                journal_file=cfg.journal_file,
                suggested_notes_file=cfg.suggested_notes_file,
                webhook_url_file=cfg.notify_webhook_url_file,
            )
            clearances = BenignClearanceTracker()
            recent: deque[str] = deque(maxlen=5)
            sem = asyncio.Semaphore(2)
            tasks: set[asyncio.Task[None]] = set()
            in_flight: dict[str, int] = {}

            ev_non_urgent = SemanticEvent(
                timestamp=100.0,
                entity_id="sensor.garage_power_monitor_ct_clamp_11_power",
                friendly_name="CT Clamp 11",
                kind="state_change",
                old_state="8",
                new_state="200",
                detail="8.0W -> 200W",
                urgent=False,
            )

            # Mutate shadow state after capturing snapshot to verify flush-time snapshot is used.
            flush_snapshot = "Climate: hallway_2_thermostat=heat_cool(hvac_action=heating)"
            shadow.entities["sensor.other"] = EntityState(entity_id="sensor.other", state="mutated")

            await _process_episode(
                config=cfg,
                events=[ev_non_urgent],
                context_summary=flush_snapshot,
                shadow=shadow,
                tier1=tier1,  # type: ignore[arg-type]
                tier2=tier2,  # type: ignore[arg-type]
                alerts=alerts,
                clearances=clearances,
                recent_episodes=recent,
                now=100.0,
                tier2_semaphore=sem,
                tier2_tasks=tasks,
                in_flight_entities=in_flight,
            )
            # _process_episode returned without waiting for Tier 2 to finish.
            self.assertEqual(len(tasks), 1)
            await asyncio.to_thread(tier2.started.wait, 2.0)
            self.assertTrue(tier2.started.is_set())
            self.assertEqual(tier1.seen_contexts[0], flush_snapshot)
            self.assertEqual(tier2.calls[0], flush_snapshot)

            # Duplicate non-urgent episode while Tier 2 is in flight is suppressed.
            await _process_episode(
                config=cfg,
                events=[ev_non_urgent],
                context_summary=flush_snapshot,
                shadow=shadow,
                tier1=tier1,  # type: ignore[arg-type]
                tier2=tier2,  # type: ignore[arg-type]
                alerts=alerts,
                clearances=clearances,
                recent_episodes=recent,
                now=105.0,
                tier2_semaphore=sem,
                tier2_tasks=tasks,
                in_flight_entities=in_flight,
            )
            self.assertEqual(len(tasks), 1)
            self.assertIn("[suppressed_inflight] Test escalation", recent)

            # Urgent event for the same entity bypasses in-flight suppression.
            ev_urgent = SemanticEvent(
                timestamp=106.0,
                entity_id="sensor.garage_power_monitor_ct_clamp_11_power",
                friendly_name="CT Clamp 11",
                kind="state_change",
                old_state="200",
                new_state="unavailable",
                detail="200W -> unavailable",
                urgent=True,
            )
            await _process_episode(
                config=cfg,
                events=[ev_urgent],
                context_summary=flush_snapshot,
                shadow=shadow,
                tier1=tier1,  # type: ignore[arg-type]
                tier2=tier2,  # type: ignore[arg-type]
                alerts=alerts,
                clearances=clearances,
                recent_episodes=recent,
                now=106.0,
                tier2_semaphore=sem,
                tier2_tasks=tasks,
                in_flight_entities=in_flight,
            )
            self.assertEqual(len(tasks), 2)

            tier2.release.set()
            await asyncio.gather(*list(tasks))
            self.assertEqual(in_flight, {})
            self.assertEqual(len(tier2.calls), 2)
            journal_text = alerts.read_recent_journal(max_lines=20)
            self.assertIn('"in_flight": true', journal_text)

    async def test_ignore_records_compact_factual_summary_not_tier1_prose(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cfg = _make_config(root)
            shadow = ShadowState()
            tier1 = _StubTier1(
                Tier1Verdict(
                    action="ignore",
                    reason="known pattern during the night when the resident is awake",
                    note="",
                    entities_of_interest=[],
                )
            )
            tier2 = _BlockingTier2()
            alerts = AlertManager(
                state_file=cfg.state_file,
                journal_file=cfg.journal_file,
                suggested_notes_file=cfg.suggested_notes_file,
                webhook_url_file=cfg.notify_webhook_url_file,
            )
            clearances = BenignClearanceTracker()
            recent: deque[str] = deque(maxlen=5)
            ev = SemanticEvent(
                timestamp=1798361459.0,
                entity_id="sensor.garage_power_monitor_ct_clamp_4_power",
                friendly_name="CT Clamp 4",
                kind="state_change",
                old_state="5.0",
                new_state="45.0",
                detail="5.0W -> 45W",
                urgent=False,
            )
            await _process_episode(
                config=cfg,
                events=[ev],
                context_summary="sleep_state=Awake",
                shadow=shadow,
                tier1=tier1,  # type: ignore[arg-type]
                tier2=tier2,  # type: ignore[arg-type]
                alerts=alerts,
                clearances=clearances,
                recent_episodes=recent,
                now=1798361459.0,
            )
            self.assertEqual(len(recent), 1)
            entry = recent[0]
            self.assertRegex(
                entry,
                r"^\[ignore\] \d{2}:\d{2} garage_power_monitor_ct_clamp_4_power \(5\.0W -> 45W\)$",
            )
            self.assertNotIn("during the night", entry)
            self.assertNotIn("awake", entry)

    def test_run_audit_uses_compact_journal_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cfg = _make_config(root)
            alerts = AlertManager(
                state_file=cfg.state_file,
                journal_file=cfg.journal_file,
                suggested_notes_file=cfg.suggested_notes_file,
                webhook_url_file=cfg.notify_webhook_url_file,
            )
            alerts.append_journal(
                {
                    "ts": 1798380000.0,
                    "source": "tier1_watch",
                    "entities": [],
                    "events": [
                        {
                            "entity_id": f"sensor.bulk_{i}",
                            "kind": "state_change",
                            "detail": "z" * 100,
                        }
                        for i in range(150)
                    ],
                    "reason": "Lots of sensor noise",
                    "note": "Review trend",
                }
            )
            seen_excerpts: list[str] = []

            class _StubAuditTier2:
                def run_deep_audit(
                    self, journal_excerpt: str, active_alerts: list[str]
                ) -> Tier2Verdict:
                    del active_alerts
                    seen_excerpts.append(journal_excerpt)
                    return Tier2Verdict(
                        alert=False,
                        severity="none",
                        fingerprint="audit_clean",
                        title="Audit clean",
                        message="All good.",
                        evidence=[],
                    )

            with (
                patch("ha_monitor.daemon.sync_readonly_mcp_config"),
                patch(
                    "ha_monitor.daemon._build_components",
                    return_value=(None, _StubAuditTier2(), alerts),
                ),
            ):
                rc = run_audit(cfg)

            self.assertEqual(rc, 0)
            self.assertEqual(len(seen_excerpts), 1)
            self.assertNotIn("z" * 20, seen_excerpts[0])
            self.assertIn("events=150", seen_excerpts[0])
            self.assertIn("Lots of sensor noise", seen_excerpts[0])
            journal_raw = alerts.read_recent_journal(max_lines=10)
            self.assertIn('"source": "deep_audit"', journal_raw)
            self.assertIn('"fingerprint": "audit_clean"', journal_raw)


if __name__ == "__main__":
    unittest.main()
