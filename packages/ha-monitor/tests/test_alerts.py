"""Unit tests for AlertManager."""

from __future__ import annotations

from pathlib import Path
import tempfile
import unittest

from ha_monitor.alerts import AlertManager
from ha_monitor.tier2 import Tier2Verdict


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


if __name__ == "__main__":
    unittest.main()
