"""Unit tests for AlertManager."""

from __future__ import annotations

from pathlib import Path
import tempfile
import unittest

from ha_monitor.alerts import (
    AlertManager,
    BenignClearanceTracker,
    build_notification_actions,
)
from ha_monitor.filter import SemanticEvent
from ha_monitor.tier2 import ProposedAction, Tier2Verdict


class AlertManagerTest(unittest.TestCase):
    def test_cooldown_escalation_and_baseline_note_dedup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            webhook = root / "notify-webhook-url"
            webhook.write_text("https://ha.invalid/api/webhook/test\n", encoding="utf-8")
            sent: list[dict] = []

            def fake_post(url: str, payload: dict, timeout: float) -> int:
                del timeout
                sent.append({"url": url, "payload": payload})
                return 200

            mgr = AlertManager(
                state_file=root / "state.json",
                journal_file=root / "journal.jsonl",
                suggested_notes_file=root / "notes.md",
                webhook_url_file=webhook,
                cooldown_seconds=3600.0,
                post_fn=fake_post,
            )

            warn = Tier2Verdict(
                alert=True,
                severity="warning",
                fingerprint="rack_warm",
                title="Rack warm",
                message="Closet 1 elevated",
                evidence=["temp=88F"],
                suggested_baseline_note="Closet 1 hits 88F during backups",
            )
            self.assertTrue(mgr.dispatch(warn, now=1000.0))
            self.assertEqual(len(sent), 1)
            # Duplicate within cooldown suppressed.
            self.assertFalse(mgr.dispatch(warn, now=1500.0))
            self.assertEqual(len(sent), 1)
            # Escalation to critical bypasses cooldown.
            crit = Tier2Verdict(
                alert=True,
                severity="critical",
                fingerprint="rack_warm",
                title="Rack overheating",
                message="Closet 1 at 96F",
                evidence=["temp=96F"],
                suggested_baseline_note="Closet 1 hits 88F during backups",
            )
            self.assertTrue(mgr.dispatch(crit, now=1600.0))
            self.assertEqual(len(sent), 2)
            # After cooldown expires, dispatches again.
            self.assertTrue(mgr.dispatch(crit, now=6000.0))
            self.assertEqual(len(sent), 3)

            notes_text = (root / "notes.md").read_text(encoding="utf-8")
            self.assertEqual(notes_text.count("Closet 1 hits 88F during backups"), 1)

    def test_journal_rotation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            mgr = AlertManager(
                state_file=root / "state.json",
                journal_file=root / "journal.jsonl",
                suggested_notes_file=root / "notes.md",
                webhook_url_file=root / "missing",
                journal_max_bytes=50,
            )
            mgr.append_journal({"msg": "x" * 60})
            mgr.append_journal({"msg": "y"})
            self.assertTrue((root / "journal.jsonl.1").is_file())
            self.assertIn('"y"', mgr.read_recent_journal())

    def test_dynamic_actions_validation_and_learn_baseline(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            webhook = root / "notify-webhook-url"
            webhook.write_text("https://ha.invalid/api/webhook/test\n", encoding="utf-8")
            baseline = root / "home-baseline.md"
            baseline.write_text("# Home Baseline\n\n- Initial rule\n", encoding="utf-8")
            sent: list[dict] = []

            def fake_post(url: str, payload: dict, timeout: float) -> int:
                del url, timeout
                sent.append(payload)
                return 200

            mgr = AlertManager(
                state_file=root / "state.json",
                journal_file=root / "journal.jsonl",
                suggested_notes_file=root / "notes.md",
                webhook_url_file=webhook,
                baseline_file=baseline,
                action_ttl_seconds=1800.0,
                post_fn=fake_post,
            )

            verdict = Tier2Verdict(
                alert=True,
                severity="warning",
                fingerprint="garage_left_open",
                title="Garage left open",
                message="Garage door open for 25 minutes while asleep.",
                evidence=["cover.garage_door=open"],
                suggested_baseline_note="Garage door open briefly around 22:00 is normal.",
                proposed_actions=[
                    ProposedAction(
                        title="Close Garage Door",
                        service="cover.close_cover",
                        entity_id="cover.garage_door",
                    ),
                    # Disallowed unsafe service must be dropped.
                    ProposedAction(
                        title="Unlock Front Door",
                        service="lock.unlock",
                        entity_id="lock.front_door",
                    ),
                    # Domain mismatch must be dropped.
                    ProposedAction(
                        title="Wrong Domain",
                        service="cover.close_cover",
                        entity_id="light.garage",
                    ),
                    # Hallucinated entity not in ShadowState must be dropped.
                    ProposedAction(
                        title="Turn Off Ghost",
                        service="light.turn_off",
                        entity_id="light.does_not_exist",
                    ),
                    ProposedAction(
                        title="Turn Off Garage Light Very Long Title",
                        service="light.turn_off",
                        entity_id="light.garage",
                    ),
                ],
            )
            valid = {"cover.garage_door", "lock.front_door", "light.garage"}
            self.assertTrue(mgr.dispatch(verdict, now=1000.0, valid_entities=valid))
            actions = sent[0]["actions"]
            self.assertEqual(len(actions), 3)
            self.assertEqual(
                actions[0],
                {
                    "action": "HAMON|cover.close_cover|cover.garage_door|2800",
                    "title": "Close Garage Door",
                },
            )
            self.assertEqual(
                actions[1]["action"],
                "HAMON|light.turn_off|light.garage|2800",
            )
            self.assertLessEqual(len(actions[1]["title"]), 24)
            self.assertEqual(
                actions[2],
                {
                    "action": "HAMON_LEARN|garage_left_open",
                    "title": "Normal (Learn)",
                },
            )

            # Tapping Normal (Learn) promotes the saved note into home-baseline.md.
            learned = mgr.apply_learned_baseline("garage_left_open")
            self.assertEqual(
                learned, "Garage door open briefly around 22:00 is normal."
            )
            content = baseline.read_text(encoding="utf-8")
            self.assertIn("## Learned Patterns", content)
            self.assertIn(
                "- `garage_left_open`: Garage door open briefly around 22:00 is normal.",
                content,
            )
            # Duplicate feedback is a no-op once cleared.
            self.assertIsNone(mgr.apply_learned_baseline("garage_left_open"))

    def test_build_notification_actions_caps_at_two_proposed(self) -> None:
        verdict = Tier2Verdict(
            alert=True,
            severity="warning",
            fingerprint="many_lights",
            title="Lights left on",
            message="Several lights on.",
            evidence=[],
            proposed_actions=[
                ProposedAction("Light 1", "light.turn_off", "light.one"),
                ProposedAction("Light 2", "light.turn_off", "light.two"),
                ProposedAction("Light 3", "light.turn_off", "light.three"),
            ],
        )
        actions = build_notification_actions(verdict, None, now=500.0, ttl_seconds=600.0)
        self.assertEqual(len(actions), 3)
        self.assertTrue(actions[0]["action"].endswith("|1100"))
        self.assertEqual(actions[2]["action"], "HAMON_LEARN|many_lights")

    def test_suggested_notes_reading_hash_and_info_nudge(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            webhook = root / "notify-webhook-url"
            webhook.write_text("https://ha.invalid/api/webhook/test\n", encoding="utf-8")
            sent: list[dict] = []

            def fake_post(url: str, payload: dict, timeout: float) -> int:
                del url, timeout
                sent.append(payload)
                return 200

            mgr = AlertManager(
                state_file=root / "state.json",
                journal_file=root / "journal.jsonl",
                suggested_notes_file=root / "notes.md",
                webhook_url_file=webhook,
                post_fn=fake_post,
            )
            self.assertEqual(mgr.read_suggested_notes(), [])
            mgr.record_baseline_note("CT 13 is HVAC blower", "ct13_hvac")
            self.assertEqual(
                mgr.read_suggested_notes(), ["- `ct13_hvac`: CT 13 is HVAC blower"]
            )
            mgr.record_reviewed_notes_hash("abc123")
            self.assertEqual(mgr.last_reviewed_notes_hash(), "abc123")
            self.assertTrue(
                mgr.send_info_nudge(
                    "baseline_review", "Baseline Review Ready", "1 note waiting"
                )
            )
            self.assertEqual(sent[0]["severity"], "info")
            self.assertTrue(sent[0]["notify_info"])

    def test_benign_clearance_tracker_suppresses_non_urgent_repeat_escalations(self) -> None:
        tracker = BenignClearanceTracker(cooldown_seconds=1800.0, context_ttl_seconds=7200.0)
        tracker.record(
            ["sensor.ct_clamp_4", "sensor.ct_clamp_a", "lock.front_door"],
            "CT Clamp 4 is a normal kitchen cooking appliance.",
            now=1000.0,
        )
        self.assertEqual(
            tracker.active_notes(1500.0),
            ["CT Clamp 4 is a normal kitchen cooking appliance."],
        )

        ct4_ev = SemanticEvent(
            timestamp=1200.0,
            entity_id="sensor.ct_clamp_4",
            friendly_name="CT Clamp 4",
            kind="state_change",
            old_state="1800",
            new_state="10",
            detail="1800W -> 10W",
            urgent=False,
        )
        # Same non-urgent entity within cooldown is suppressed.
        self.assertTrue(tracker.is_suppressed([ct4_ev], ["sensor.ct_clamp_4"], now=1200.0))

        # Urgent event is NEVER suppressed.
        urgent_ev = SemanticEvent(
            timestamp=1200.0,
            entity_id="sensor.ct_clamp_4",
            friendly_name="CT Clamp 4",
            kind="state_change",
            old_state="1800",
            new_state="unavailable",
            detail="1800W -> unavailable",
            urgent=True,
        )
        self.assertFalse(tracker.is_suppressed([urgent_ev], ["sensor.ct_clamp_4"], now=1200.0))

        # Safety/security domains (e.g. lock) are NEVER suppressed.
        lock_ev = SemanticEvent(
            timestamp=1200.0,
            entity_id="lock.front_door",
            friendly_name="Front Door",
            kind="state_change",
            old_state="locked",
            new_state="unlocked",
            detail="locked -> unlocked",
            urgent=False,
        )
        self.assertFalse(tracker.is_suppressed([lock_ev], ["lock.front_door"], now=1200.0))

        # New unrelated entity is NOT suppressed.
        other_ev = SemanticEvent(
            timestamp=1200.0,
            entity_id="sensor.ct_clamp_7",
            friendly_name="CT Clamp 7",
            kind="state_change",
            old_state="0",
            new_state="1500",
            detail="0W -> 1500W",
            urgent=False,
        )
        self.assertFalse(
            tracker.is_suppressed([ct4_ev, other_ev], ["sensor.ct_clamp_4", "sensor.ct_clamp_7"], now=1200.0)
        )

        # After cooldown expires (now=3000 > 2800), cooldown lifts while context note remains.
        self.assertFalse(tracker.is_suppressed([ct4_ev], ["sensor.ct_clamp_4"], now=3000.0))
        self.assertEqual(len(tracker.active_notes(3000.0)), 1)
        # After context TTL expires (now=9000 > 8200), note expires too.
        self.assertEqual(tracker.active_notes(9000.0), [])

    def test_benign_clearance_ignores_hallucinated_eoi_and_dedups_by_entity_set(self) -> None:
        tracker = BenignClearanceTracker(cooldown_seconds=7200.0, context_ttl_seconds=21600.0, max_notes=6)
        tracker.record(["sensor.ct_clamp_11"], "First CT11 note", now=100.0)
        tracker.record(["sensor.ct_clamp_11"], "Updated CT11 note", now=200.0)
        self.assertEqual(tracker.active_notes(250.0), ["Updated CT11 note"])

        ct11_ev = SemanticEvent(
            timestamp=300.0,
            entity_id="sensor.ct_clamp_11",
            friendly_name="CT Clamp 11",
            kind="state_change",
            old_state="61",
            new_state="7.9",
            detail="61W -> 7.9W",
            urgent=False,
        )
        # Hallucinated/truncated or extra unrelated EOI must NOT defeat suppression.
        self.assertTrue(
            tracker.is_suppressed(
                [ct11_ev],
                ["sensor.ct_clamp_11", "sensor.hallucinated_truncated_id"],
                now=300.0,
            )
        )

        # Adding 6 more distinct entity sets trims to max_notes=6.
        for idx in range(6):
            tracker.record([f"sensor.extra_{idx}"], f"Note {idx}", now=400.0 + idx)
        notes = tracker.active_notes(500.0)
        self.assertEqual(len(notes), 6)
        self.assertNotIn("Updated CT11 note", notes)
        self.assertIn("Note 5", notes)


if __name__ == "__main__":
    unittest.main()
