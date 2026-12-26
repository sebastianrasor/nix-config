"""Unit tests for Tier2Investigator and MCP config derivation."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from ha_monitor.filter import SemanticEvent
from ha_monitor.tier1 import Tier1Verdict
from ha_monitor.tier2 import (
    EAGER_MCP_TOOLS,
    READONLY_MCP_TOOLS,
    Tier2Investigator,
    parse_agy_output,
    sync_readonly_mcp_config,
)


class Tier2Test(unittest.TestCase):
    def test_sync_readonly_mcp_config(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            global_cfg = Path(tmp) / "global_mcp.json"
            ws_cfg = Path(tmp) / "workspace" / ".agents" / "mcp_config.json"
            global_cfg.write_text(
                json.dumps(
                    {
                        "mcpServers": {
                            "ha-mcp": {
                                "serverUrl": "https://example.invalid/api/webhook/secret",
                                "headers": {"Authorization": "Bearer x"},
                            },
                            "other-server": {"command": "ignored"},
                        }
                    }
                ),
                encoding="utf-8",
            )
            self.assertTrue(sync_readonly_mcp_config(global_cfg, ws_cfg))
            mode = os.stat(ws_cfg).st_mode & 0o777
            self.assertEqual(mode, 0o600)
            written = json.loads(ws_cfg.read_text(encoding="utf-8"))
            self.assertEqual(list(written["mcpServers"].keys()), ["ha-mcp"])
            ha = written["mcpServers"]["ha-mcp"]
            self.assertEqual(ha["enabledTools"], READONLY_MCP_TOOLS)
            self.assertEqual(
                set(ha["tools"].keys()), set(EAGER_MCP_TOOLS)
            )
            self.assertNotIn("ha_call_service", ha["enabledTools"])

    def test_parse_agy_output_and_investigate_command(self) -> None:
        envelope = {
            "status": "SUCCESS",
            "response": "",
            "structured_output": {
                "alert": True,
                "severity": "warning",
                "fingerprint": "back_door_night",
                "title": "Back door unlocked",
                "message": "Unlocked while asleep.",
                "evidence": ["lock.back_door changed at 02:14"],
                "suggested_baseline_note": "",
                "proposed_actions": [
                    {
                        "title": "Lock Back Door",
                        "service": "lock.lock",
                        "entity_id": "lock.back_door",
                    }
                ],
            },
        }
        verdict = parse_agy_output(json.dumps(envelope))
        self.assertTrue(verdict.alert)
        self.assertEqual(verdict.severity, "warning")
        self.assertEqual(verdict.fingerprint, "back_door_night")
        self.assertEqual(len(verdict.proposed_actions), 1)
        self.assertEqual(verdict.proposed_actions[0].service, "lock.lock")
        self.assertEqual(verdict.proposed_actions[0].entity_id, "lock.back_door")

        captured_cmd: list[str] = []

        def fake_run(cmd: list[str], cwd: Path, timeout: float) -> subprocess.CompletedProcess[str]:
            del cwd, timeout
            captured_cmd.extend(cmd)
            return subprocess.CompletedProcess(
                cmd, returncode=0, stdout=json.dumps(envelope), stderr=""
            )

        with tempfile.TemporaryDirectory() as tmp:
            inv = Tier2Investigator(
                agy_bin="agy",
                workspace_dir=Path(tmp),
                settings_file=Path(tmp) / "monitor-settings.json",
                schema_file=Path(tmp) / "verdict-schema.json",
                run_fn=fake_run,
            )
            result = inv.investigate_escalation(
                events=[
                    SemanticEvent(
                        timestamp=1700000000.0,
                        entity_id="lock.back_door",
                        friendly_name="Back Door Lock",
                        kind="state_change",
                        old_state="locked",
                        new_state="unlocked",
                        detail="locked -> unlocked",
                        urgent=True,
                    )
                ],
                context_summary="sleep_state=Asleep",
                tier1_verdict=Tier1Verdict(
                    action="escalate",
                    reason="Door unlocked",
                    note="Check context",
                    entities_of_interest=["lock.back_door"],
                ),
                recent_episodes=[],
            )
            self.assertEqual(result.fingerprint, "back_door_night")
            self.assertIn("--settings", captured_cmd)
            self.assertIn("--json-schema", captured_cmd)
            self.assertIn("gemini-4-neon-medium", captured_cmd)

    def test_parse_agy_output_error_raises(self) -> None:
        with self.assertRaises(RuntimeError):
            parse_agy_output(json.dumps({"status": "ERROR", "error": "boom"}))

    def test_run_baseline_review_resumes_and_falls_back(self) -> None:
        calls: list[list[str]] = []

        def fake_run(cmd: list[str], cwd: Path, timeout: float) -> subprocess.CompletedProcess[str]:
            del cwd, timeout
            calls.append(cmd)
            if "--resume" in cmd:
                return subprocess.CompletedProcess(
                    cmd, returncode=1, stdout="", stderr="conversation not found"
                )
            return subprocess.CompletedProcess(
                cmd,
                returncode=0,
                stdout=json.dumps(
                    {
                        "status": "SUCCESS",
                        "conversation_id": "new-curator-id",
                        "response": "1. Proposed rule",
                    }
                ),
                stderr="",
            )

        with tempfile.TemporaryDirectory() as tmp:
            inv = Tier2Investigator(
                agy_bin="agy",
                workspace_dir=Path(tmp),
                settings_file=Path(tmp) / "monitor-settings.json",
                schema_file=Path(tmp) / "verdict-schema.json",
                run_fn=fake_run,
            )
            conv_id, response = inv.run_baseline_review(
                baseline_text="# Home Baseline",
                suggested_notes=["- `fp1`: Fridge cycles every 26m"],
                conversation_id="stale-id",
                model="gemini-4-neon-low",
            )
            self.assertEqual(conv_id, "new-curator-id")
            self.assertEqual(response, "1. Proposed rule")
            self.assertEqual(len(calls), 2)
            self.assertIn("--resume", calls[0])
            self.assertIn("stale-id", calls[0])
            self.assertNotIn("--resume", calls[1])


if __name__ == "__main__":
    unittest.main()
