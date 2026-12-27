"""Unit tests for Tier1Watcher."""

from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest

from ha_monitor.filter import SemanticEvent
from ha_monitor.tier1 import (
    SYSTEM_PROMPT_HEADER,
    TIER1_JSON_SCHEMA,
    Tier1Watcher,
    _format_aliases,
    format_episode,
)


class Tier1WatcherTest(unittest.TestCase):
    def test_payload_and_baseline_caching_and_verdict_parsing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            baseline = Path(tmp) / "home-baseline.md"
            baseline.write_text("Desk cover stays open normally.", encoding="utf-8")
            captured: list[dict] = []

            def fake_post(url: str, payload: dict, timeout: float) -> dict:
                captured.append({"url": url, "payload": payload, "timeout": timeout})
                return {
                    "choices": [
                        {
                            "message": {
                                "content": json.dumps(
                                    {
                                        "action": "escalate",
                                        "reason": "Back door unlocked while asleep",
                                        "note": "Check lock history",
                                        "entities_of_interest": ["lock.back_door"],
                                    }
                                )
                            }
                        }
                    ]
                }

            watcher = Tier1Watcher(
                llama_url="http://172.30.0.1:11435/",
                baseline_file=baseline,
                post_fn=fake_post,
            )
            ev = SemanticEvent(
                timestamp=1700000000.0,
                entity_id="lock.back_door",
                friendly_name="Back Door Lock",
                kind="state_change",
                old_state="locked",
                new_state="unlocked",
                detail="locked -> unlocked",
                urgent=True,
            )
            verdict = watcher.evaluate(
                events=[ev],
                context_summary="sleep_state=Asleep",
                recent_episodes=["[ignore] quiet"],
                active_alerts=[],
                recent_clearances=["CT Clamp 4 is normal kitchen cooking."],
            )
            self.assertEqual(verdict.action, "escalate")
            self.assertEqual(verdict.entities_of_interest, ["lock.back_door"])
            self.assertEqual(
                captured[0]["url"], "http://172.30.0.1:11435/v1/chat/completions"
            )
            sys_msg = captured[0]["payload"]["messages"][0]["content"]
            user_msg = captured[0]["payload"]["messages"][1]["content"]
            self.assertIn("Desk cover stays open normally.", sys_msg)
            self.assertIn("CT Clamp 4 is normal kitchen cooking.", user_msg)
            self.assertEqual(
                captured[0]["payload"]["chat_template_kwargs"],
                {"enable_thinking": True},
            )
            self.assertEqual(captured[0]["payload"]["max_tokens"], 768)
            self.assertEqual(captured[0]["payload"]["reasoning_budget_tokens"], 256)
            self.assertNotIn("temperature", captured[0]["payload"])

    def test_malformed_json_falls_back_to_log_watch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            watcher = Tier1Watcher(
                llama_url="http://127.0.0.1:11435",
                baseline_file=Path(tmp) / "missing.md",
            )
            verdict = watcher.parse_response(
                {"choices": [{"message": {"content": "not valid json"}}]}
            )
            self.assertEqual(verdict.action, "log_watch")

    def test_extract_json_strips_thinking_blocks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            watcher = Tier1Watcher(
                llama_url="http://127.0.0.1:11435",
                baseline_file=Path(tmp) / "missing.md",
            )
            payload_json = json.dumps(
                {
                    "reason": "Compressor started normally.",
                    "action": "ignore",
                    "note": "Normal fridge cycle.",
                    "entities_of_interest": ["sensor.garage_power_monitor_ct_clamp_4_power"],
                }
            )
            for wrapped in (
                f"<|channel>thought\nLet's compare {{braces}} carefully.\n<channel|>\n{payload_json}",
                f"<think>\nQuick check of fridge cycle.\n</think>\n```json\n{payload_json}\n```",
            ):
                verdict = watcher.parse_response(
                    {"choices": [{"message": {"content": wrapped}}]}
                )
                self.assertEqual(verdict.action, "ignore")
                self.assertEqual(verdict.reason, "Compressor started normally.")
                self.assertEqual(
                    verdict.entities_of_interest,
                    ["sensor.garage_power_monitor_ct_clamp_4_power"],
                )

    def test_schema_order_and_causal_prompt(self) -> None:
        prop_keys = list(TIER1_JSON_SCHEMA["properties"].keys())
        req_keys = list(TIER1_JSON_SCHEMA["required"])
        self.assertEqual(prop_keys, ["reason", "action", "note", "entities_of_interest"])
        self.assertEqual(req_keys, ["reason", "action", "note", "entities_of_interest"])
        self.assertEqual(TIER1_JSON_SCHEMA["properties"]["entities_of_interest"]["maxItems"], 8)
        self.assertIn("stopped_heating", SYSTEM_PROMPT_HEADER)
        self.assertIn("autonomous", SYSTEM_PROMPT_HEADER.lower())
        self.assertIn("human-driven", SYSTEM_PROMPT_HEADER.lower())
        self.assertNotIn("24/7", SYSTEM_PROMPT_HEADER)

    def test_format_aliases_and_episode_lines(self) -> None:
        self.assertEqual(
            _format_aliases(
                "Power Monitor CT Clamp 1 Power",
                (
                    "Laundry Room Washer GFCI Power",
                    "Washer GFCI Power",
                    "Breaker 23 Power",
                ),
            ),
            "Laundry Room Washer GFCI; Breaker 23",
        )
        self.assertEqual(
            _format_aliases(
                "Power Monitor CT Clamp 5 Power",
                (
                    "Back Porch, Bedroom 2, Bedroom 3, Bathroom 2, Hallway 2, Kitchen, Living Room Lights Power",
                    "Back Porch, Bedroom 2, Nook, Kitchen, Living Room, Hall, Hall Bath, Bedroom 3 Lights Power",
                    "Breaker 27 Power",
                ),
            ),
            "Back Porch, Bedroom 2, Bedroom 3, Bathroom 2, Hallway 2, Kitchen, Living Room Lights; Breaker 27",
        )
        ev_aliased = SemanticEvent(
            timestamp=1700000000.0,
            entity_id="sensor.garage_power_monitor_ct_clamp_1_power",
            friendly_name="Power Monitor CT Clamp 1 Power",
            kind="state_change",
            old_state="6.5",
            new_state="520",
            detail="6.5W -> 520W",
            aliases=(
                "Laundry Room Washer GFCI Power",
                "Washer GFCI Power",
                "Breaker 23 Power",
            ),
        )
        ev_plain = SemanticEvent(
            timestamp=1700000001.0,
            entity_id="lock.back_door",
            friendly_name="Back Door Lock",
            kind="dwell_exceeded",
            old_state="unlocked",
            new_state="unlocked",
            detail="unlocked for 15 min",
        )
        ev_non_state_aliased = SemanticEvent(
            timestamp=1700000002.0,
            entity_id="sensor.garage_power_monitor_ct_clamp_1_power",
            friendly_name="Power Monitor CT Clamp 1 Power",
            kind="sensor_flatlined",
            old_state="6.5",
            new_state="6.5",
            detail="unchanged",
            aliases=("Laundry Room Washer GFCI Power", "Breaker 23 Power"),
        )
        formatted = format_episode([ev_aliased, ev_plain, ev_non_state_aliased]).splitlines()
        self.assertIn(
            "Power Monitor CT Clamp 1 Power [aka: Laundry Room Washer GFCI; Breaker 23] (sensor.garage_power_monitor_ct_clamp_1_power): 6.5W -> 520W",
            formatted[0],
        )
        self.assertNotIn("[aka:", formatted[1])
        self.assertIn("[dwell_exceeded] Back Door Lock (lock.back_door): unlocked for 15 min", formatted[1])
        self.assertIn(
            "[sensor_flatlined] Power Monitor CT Clamp 1 Power [aka: Laundry Room Washer GFCI; Breaker 23] (sensor.garage_power_monitor_ct_clamp_1_power): unchanged",
            formatted[2],
        )


if __name__ == "__main__":
    unittest.main()
