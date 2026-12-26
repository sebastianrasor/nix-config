"""Unit tests for EpisodeCoalescer."""

from __future__ import annotations

import unittest

from ha_monitor.coalescer import EpisodeCoalescer
from ha_monitor.filter import SemanticEvent


def _ev(ts: float, eid: str, urgent: bool = False) -> SemanticEvent:
    return SemanticEvent(
        timestamp=ts,
        entity_id=eid,
        friendly_name=eid,
        kind="state_change",
        old_state="off",
        new_state="on",
        detail="off -> on",
        urgent=urgent,
    )


class EpisodeCoalescerTest(unittest.TestCase):
    def test_quiet_window_and_max_cap(self) -> None:
        c = EpisodeCoalescer(quiet_seconds=15.0, max_seconds=45.0, urgent_flush_seconds=3.0)
        self.assertIsNone(c.next_deadline())
        c.add(_ev(10.0, "a"), now=10.0)
        self.assertEqual(c.next_deadline(), 25.0)
        self.assertFalse(c.should_flush(24.9))
        c.add(_ev(20.0, "b"), now=20.0)
        self.assertEqual(c.next_deadline(), 35.0)
        # Keep extending until capped by first_ts + 45 = 55.
        c.add(_ev(32.0, "c"), now=32.0)
        c.add(_ev(44.0, "d"), now=44.0)
        self.assertEqual(c.next_deadline(), 55.0)
        self.assertTrue(c.should_flush(55.0))
        flushed = c.flush(55.0)
        self.assertEqual([e.entity_id for e in flushed], ["a", "b", "c", "d"])
        self.assertEqual(len(c), 0)

    def test_urgent_fast_flush_and_chronological_sort(self) -> None:
        c = EpisodeCoalescer(quiet_seconds=15.0, max_seconds=45.0, urgent_flush_seconds=3.0)
        c.add(_ev(100.0, "late"), now=100.0)
        c.add(_ev(99.0, "early", urgent=True), now=101.0)
        self.assertEqual(c.next_deadline(), 104.0)
        self.assertFalse(c.should_flush(103.5))
        self.assertTrue(c.should_flush(104.0))
        flushed = c.flush(104.0)
        self.assertEqual([e.entity_id for e in flushed], ["early", "late"])


if __name__ == "__main__":
    unittest.main()
