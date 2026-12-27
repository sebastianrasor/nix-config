"""Unit tests for Tier2Investigator and MCP config derivation."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from ha_monitor.config import MonitorConfig
from ha_monitor.filter import SemanticEvent
from ha_monitor.tier1 import Tier1Verdict
from ha_monitor.tier2 import (
    EAGER_MCP_TOOLS,
    MAX_ARGV_PROMPT_BYTES,
    READONLY_MCP_TOOLS,
    Tier2Investigator,
    archive_and_clean_conversation,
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
            for denied in (
                "ha_call_service",
                "ha_config_set_automation",
                "ha_manage_backup",
                "ha_manage_updates",
                "ha_write_file",
                "ha_delete_file",
                "ha_report_issue",
            ):
                self.assertNotIn(denied, ha["enabledTools"])
            for tool in (
                "ha_list_services",
                "ha_config_get_automation",
                "ha_config_get_script",
                "ha_config_get_scene",
                "ha_config_get_yaml",
                "ha_config_get_dashboard",
                "ha_config_get_category",
                "ha_config_get_label",
                "ha_config_get_calendar_events",
                "ha_config_list_helpers",
                "ha_config_list_groups",
                "ha_config_list_dashboard_resources",
                "ha_get_app",
                "ha_get_hacs_info",
                "ha_get_zone",
                "ha_list_files",
                "ha_read_file",
            ):
                self.assertIn(tool, ha["enabledTools"])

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
            prompt_text = captured_cmd[captured_cmd.index("-p") + 1]
            self.assertIn("state-independent", prompt_text)
            self.assertIn("while Asleep", prompt_text)
            self.assertIn("never call ha_manage_*", prompt_text)
            self.assertIn("human-recognizable alias or load name", prompt_text)
            self.assertEqual(
                captured_cmd[captured_cmd.index("--print-timeout") + 1], "180s"
            )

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

    def test_archive_and_clean_conversation_copies_prunes_and_cleans(self) -> None:
        cleaned_cmds: list[list[str]] = []

        def fake_run(cmd: list[str], cwd: Path, timeout: float) -> subprocess.CompletedProcess[str]:
            del cwd, timeout
            cleaned_cmds.append(cmd)
            return subprocess.CompletedProcess(cmd, returncode=0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "12345678-aaaa-bbbb-cccc-1234567890ab"
            brain = root / "brain"
            log_file = brain / cid / ".system_generated" / "logs" / "transcript.jsonl"
            log_file.parent.mkdir(parents=True)
            log_file.write_text('{"step": 0}\n', encoding="utf-8")

            transcripts = root / "transcripts"
            transcripts.mkdir()
            old1 = transcripts / "20200101-000000-old1.jsonl"
            old2 = transcripts / "20200102-000000-old2.jsonl"
            old1.write_text("old1\n", encoding="utf-8")
            old2.write_text("old2\n", encoding="utf-8")
            os.utime(old1, (1000, 1000))
            os.utime(old2, (2000, 2000))

            saved = archive_and_clean_conversation(
                agy_bin="agy",
                conversation_id=cid,
                fingerprint="ct-clamp-4/test",
                transcripts_dir=transcripts,
                brain_dir=brain,
                max_files=2,
                run_fn=fake_run,
            )
            self.assertIsNotNone(saved)
            assert saved is not None
            self.assertTrue(saved.is_file())
            self.assertEqual(saved.read_text(encoding="utf-8"), '{"step": 0}\n')
            # Oldest pruned so max_files=2 is respected.
            self.assertFalse(old1.exists())
            self.assertTrue(old2.exists())
            self.assertEqual(
                cleaned_cmds, [["agy", "conversations", "clean", "--yes", cid]]
            )

    def test_invoke_and_baseline_review_clamp_oversized_prompts(self) -> None:
        captured: list[str] = []

        def fake_run(cmd: list[str], cwd: Path, timeout: float) -> subprocess.CompletedProcess[str]:
            del cwd, timeout
            captured.append(cmd[cmd.index("-p") + 1])
            if "--json-schema" in cmd:
                payload = {
                    "status": "SUCCESS",
                    "structured_output": {
                        "alert": False,
                        "severity": "none",
                        "fingerprint": "audit_ok",
                        "title": "OK",
                        "message": "No issues.",
                        "evidence": [],
                        "suggested_baseline_note": "",
                        "proposed_actions": [],
                    },
                }
            else:
                payload = {
                    "status": "SUCCESS",
                    "conversation_id": "curator-1",
                    "response": "Looks good.",
                }
            return subprocess.CompletedProcess(
                cmd, returncode=0, stdout=json.dumps(payload), stderr=""
            )

        huge = "72.5°F — " * 16_000
        self.assertGreater(len(huge.encode("utf-8")), 150_000)

        with tempfile.TemporaryDirectory() as tmp:
            inv = Tier2Investigator(
                agy_bin="agy",
                workspace_dir=Path(tmp),
                settings_file=Path(tmp) / "monitor-settings.json",
                schema_file=Path(tmp) / "verdict-schema.json",
                run_fn=fake_run,
            )
            inv.run_deep_audit(journal_excerpt=huge, active_alerts=[])
            inv.run_baseline_review(
                baseline_text=huge,
                suggested_notes=["- `fp1`: example"],
                conversation_id=None,
            )

        self.assertEqual(len(captured), 2)
        self.assertIn("never call ha_manage_*", captured[0])
        for prompt_arg in captured:
            self.assertLessEqual(len(prompt_arg.encode("utf-8")), MAX_ARGV_PROMPT_BYTES)
            self.assertTrue(
                prompt_arg.endswith(
                    "[... prompt truncated to stay within OS argv size limit ...]"
                )
            )

    def test_run_deep_audit_uses_audit_timeout_and_readable_alias_guidance(self) -> None:
        seen_cmds: list[list[str]] = []
        seen_timeouts: list[float] = []

        def fake_run(cmd: list[str], cwd: Path, timeout: float) -> subprocess.CompletedProcess[str]:
            del cwd
            seen_cmds.append(cmd)
            seen_timeouts.append(timeout)
            payload = {
                "status": "SUCCESS",
                "structured_output": {
                    "alert": False,
                    "severity": "none",
                    "fingerprint": "audit_ok",
                    "title": "OK",
                    "message": "All clean.",
                    "evidence": [],
                    "suggested_baseline_note": "",
                    "proposed_actions": [],
                },
            }
            return subprocess.CompletedProcess(
                cmd, returncode=0, stdout=json.dumps(payload), stderr=""
            )

        with tempfile.TemporaryDirectory() as tmp:
            inv = Tier2Investigator(
                agy_bin="agy",
                workspace_dir=Path(tmp),
                settings_file=Path(tmp) / "monitor-settings.json",
                schema_file=Path(tmp) / "verdict-schema.json",
                timeout_seconds=180.0,
                audit_timeout_seconds=600.0,
                run_fn=fake_run,
            )
            inv.run_deep_audit(journal_excerpt="sample", active_alerts=[])

        self.assertEqual(len(seen_cmds), 1)
        cmd = seen_cmds[0]
        self.assertEqual(cmd[cmd.index("--print-timeout") + 1], "600s")
        self.assertEqual(seen_timeouts, [630.0])
        prompt_text = cmd[cmd.index("-p") + 1]
        self.assertIn("human-recognizable alias or load name", prompt_text)

        default_cfg = MonitorConfig.from_env({"HA_BASE_URL": "https://ha.invalid"})
        self.assertEqual(default_cfg.audit_timeout_seconds, 600.0)
        custom_cfg = MonitorConfig.from_env(
            {"HA_BASE_URL": "https://ha.invalid", "AUDIT_TIMEOUT_SECONDS": "720"}
        )
        self.assertEqual(custom_cfg.audit_timeout_seconds, 720.0)


if __name__ == "__main__":
    unittest.main()
