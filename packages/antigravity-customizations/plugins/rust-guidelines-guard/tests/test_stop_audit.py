from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HOOK_PATH = Path(__file__).resolve().parent.parent / "hooks" / "stop_audit.py"
SPEC = importlib.util.spec_from_file_location("stop_audit", HOOK_PATH)
assert SPEC is not None and SPEC.loader is not None
stop_audit = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(stop_audit)


def q(value: str) -> str:
    """Encode an arg string the same way Antigravity transcript.jsonl stores it."""
    return json.dumps(value)


def write_transcript(entries: list[dict]) -> Path:
    tmp = tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False, encoding="utf-8")
    with tmp:
        for entry in entries:
            tmp.write(json.dumps(entry) + "\n")
    return Path(tmp.name)


class StopAuditTests(unittest.TestCase):
    def base_payload(self, transcript: Path, **overrides) -> dict:
        payload = {
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": True,
            "continuationActive": False,
            "transcriptPath": str(transcript),
        }
        payload.update(overrides)
        return payload

    def test_non_rust_edits_allow_stop(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/README.md")}},
                        {"name": "edit_file", "args": {"Path": q("/repo/default.nix")}},
                    ]
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t)), {})

    def test_single_line_typo_edit_allows_stop(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {
                            "name": "edit_file",
                            "args": {
                                "Path": q("/repo/src/main.rs"),
                                "Target": q("helo"),
                                "Replacement": q("hello"),
                            },
                        }
                    ]
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t)), {})

    def test_planning_rust_docs_does_not_exempt_execution_phase(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {
                            "name": "read_file",
                            "args": {"Path": q("/home/.gemini/config/skills/rust-guidelines/SKILL.md")},
                        },
                        {
                            "name": "run_command",
                            "args": {"CommandLine": q("/scripts/rust-docs get C-DEBUG")},
                        },
                        {"name": "exit_plan_mode", "args": {"plan": q("implement")}},
                    ]
                },
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {
                            "name": "run_command",
                            "args": {"CommandLine": q("cargo clippy --all-targets")},
                        },
                    ]
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        res = stop_audit.evaluate_stop(self.base_payload(t))
        self.assertEqual(res.get("decision"), "continue")
        self.assertIn("rust-docs", res["reason"])
        self.assertNotIn("have not run cargo clippy", res["reason"])

    def test_edit_after_clippy_requires_recheck(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/Cargo.toml")}},
                        {
                            "name": "run_command",
                            "args": {"CommandLine": q("/scripts/rust-docs get C-CUSTOM-TYPE")},
                        },
                        {
                            "name": "run_command",
                            "args": {"CommandLine": q("cargo clippy --all-targets")},
                        },
                        {
                            "name": "edit_file",
                            "args": {
                                "Path": q("/repo/src/lib.rs"),
                                "Target": q("a\nb"),
                                "Replacement": q("a\nc"),
                            },
                        },
                    ]
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        res = stop_audit.evaluate_stop(self.base_payload(t))
        self.assertEqual(res.get("decision"), "continue")
        self.assertIn("cargo clippy", res["reason"])
        self.assertNotIn("did not consult rust-docs", res["reason"])

    def test_consulted_and_clippy_after_last_edit_allows_stop(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {
                            "name": "run_command",
                            "args": {"CommandLine": q("/scripts/rust-docs search anyhow")},
                        },
                        {
                            "name": "run_command",
                            "args": {"CommandLine": q("nix flake check")},
                        },
                    ]
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t)), {})

    def test_continuation_active_prevents_loop(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {"tool_calls": [{"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}}]},
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        self.assertEqual(
            stop_audit.evaluate_stop(self.base_payload(t, continuationActive=True)), {}
        )

    def test_non_idle_or_non_normal_stop_allows_stop(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {"tool_calls": [{"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}}]},
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t, fullyIdle=False)), {})
        self.assertEqual(
            stop_audit.evaluate_stop(self.base_payload(t, terminationReason="USER_CANCELED")), {}
        )

    def test_missing_or_corrupt_inputs_fail_open(self) -> None:
        self.assertEqual(
            stop_audit.evaluate_stop(
                self.base_payload(Path("/tmp/nonexistent-rust-guidelines-guard.jsonl"))
            ),
            {},
        )
        proc = subprocess.run(
            [sys.executable, str(HOOK_PATH)],
            input="{not valid json",
            text=True,
            capture_output=True,
            check=True,
        )
        self.assertEqual(json.loads(proc.stdout), {})

        t = write_transcript([])
        t.write_text("{corrupt line\n", encoding="utf-8")
        self.addCleanup(t.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t)), {})

    def test_double_encoded_args_decoded_correctly(self) -> None:
        self.assertEqual(stop_audit.decode_arg(q("/a/b/main.rs")), "/a/b/main.rs")
        self.assertEqual(stop_audit.decode_arg("/plain/main.rs"), "/plain/main.rs")
        self.assertEqual(stop_audit.decode_arg('"unterminated'), '"unterminated')
        self.assertEqual(stop_audit.decode_arg(123), "")


if __name__ == "__main__":
    unittest.main()
