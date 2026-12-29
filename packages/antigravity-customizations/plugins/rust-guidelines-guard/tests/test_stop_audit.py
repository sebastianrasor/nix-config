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
                            "args": {"CommandLine": q("rust-docs search anyhow")},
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

    def test_failed_clippy_or_tests_do_not_satisfy_guard(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {"name": "run_command", "args": {"CommandLine": q("rust-docs get C-DEBUG")}},
                        {
                            "name": "run_command",
                            "args": {
                                "CommandLine": q("cargo clippy --all-targets && cargo test")
                            },
                        },
                    ]
                },
                {"type": "GENERIC", "status": "DONE", "content": "wrote file"},
                {
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": "Command exited with code 0.\n\nC-DEBUG...",
                },
                {
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": "Command exited with code 101.\n\nerror: clippy failed",
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        res = stop_audit.evaluate_stop(self.base_payload(t))
        self.assertEqual(res.get("decision"), "continue")
        self.assertIn("have not run cargo clippy", res["reason"])
        self.assertIn("passing tests", res["reason"])
        self.assertNotIn("did not consult rust-docs", res["reason"])

        t_err = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {"name": "run_command", "args": {"CommandLine": q("rust-docs get C-DEBUG")}},
                        {"name": "run_command", "args": {"CommandLine": q("nix flake check")}},
                    ]
                },
                {"type": "GENERIC", "status": "DONE", "content": "wrote file"},
                {"type": "GENERIC", "status": "DONE", "content": "Command exited with code 0."},
                {"type": "GENERIC", "status": "ERROR", "content": "denied by hook"},
            ]
        )
        self.addCleanup(t_err.unlink, missing_ok=True)
        res_err = stop_audit.evaluate_stop(self.base_payload(t_err))
        self.assertEqual(res_err.get("decision"), "continue")
        self.assertIn("have not run cargo clippy", res_err["reason"])
        self.assertIn("passing tests", res_err["reason"])

    def test_clippy_plus_nextest_and_nix_checks_allow_stop(self) -> None:
        t_nextest = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {"name": "run_command", "args": {"CommandLine": q("rust-docs get C-DEBUG")}},
                        {
                            "name": "run_command",
                            "args": {
                                "CommandLine": q(
                                    "cargo clippy --all-targets && cargo nextest run"
                                )
                            },
                        },
                    ]
                },
                {"type": "GENERIC", "status": "DONE", "content": "wrote"},
                {"type": "GENERIC", "status": "DONE", "content": "Command exited with code 0."},
                {"type": "GENERIC", "status": "DONE", "content": "Command exited with code 0."},
            ]
        )
        self.addCleanup(t_nextest.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t_nextest)), {})

        t_nix = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {"name": "run_command", "args": {"CommandLine": q("rust-docs get C-DEBUG")}},
                        {
                            "name": "run_command",
                            "args": {
                                "CommandLine": q(
                                    "nix build --no-link .#checks.x86_64-linux.agy-ws .#checks.x86_64-linux.agy-ws-clippy"
                                )
                            },
                        },
                    ]
                },
            ]
        )
        self.addCleanup(t_nix.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t_nix)), {})

    def test_formatting_only_nix_build_does_not_satisfy_rust_tests(self) -> None:
        t = write_transcript(
            [
                {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
                {
                    "tool_calls": [
                        {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                        {"name": "run_command", "args": {"CommandLine": q("rust-docs get C-DEBUG")}},
                        {
                            "name": "run_command",
                            "args": {
                                "CommandLine": q(
                                    "nix build --no-link .#checks.x86_64-linux.formatting .#checks.x86_64-linux.agy-ws-clippy"
                                )
                            },
                        },
                    ]
                },
            ]
        )
        self.addCleanup(t.unlink, missing_ok=True)
        res = stop_audit.evaluate_stop(self.base_payload(t))
        self.assertEqual(res.get("decision"), "continue")
        self.assertIn("passing tests", res["reason"])
        self.assertNotIn("have not run cargo clippy", res["reason"])

    def test_background_task_outcomes_control_guard(self) -> None:
        base_calls = [
            {"source": "USER_EXPLICIT", "type": "USER_INPUT"},
            {
                "tool_calls": [
                    {"name": "write_file", "args": {"Path": q("/repo/src/main.rs")}},
                    {"name": "run_command", "args": {"CommandLine": q("rust-docs get C-DEBUG")}},
                    {
                        "name": "run_command",
                        "args": {"CommandLine": q("cargo clippy --all-targets && cargo test")},
                    },
                ]
            },
            {"type": "GENERIC", "status": "DONE", "content": "wrote file"},
            {"type": "GENERIC", "status": "DONE", "content": "Command exited with code 0."},
            {
                "type": "GENERIC",
                "status": "RUNNING",
                "content": "Tool is running as a background task with task id: conv-1/task-99\nTask logs: ...",
            },
        ]

        # Failed background task
        t_fail = write_transcript(
            [
                *base_calls,
                {
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": (
                        'sender=conv-1/task-99 content=Task id "conv-1/task-99" finished with result:\n'
                        "Command exited with code 101.\n\nerror: test failed\n"
                    ),
                },
            ]
        )
        self.addCleanup(t_fail.unlink, missing_ok=True)
        res_fail = stop_audit.evaluate_stop(self.base_payload(t_fail))
        self.assertEqual(res_fail.get("decision"), "continue")
        self.assertIn("have not run cargo clippy", res_fail["reason"])
        self.assertIn("passing tests", res_fail["reason"])

        # Canceled background task
        t_cancel = write_transcript(
            [
                *base_calls,
                {
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": (
                        'sender=conv-1/task-99 content=Task id "conv-1/task-99" was canceled with result:\n'
                        "Tool execution was canceled\n"
                    ),
                },
            ]
        )
        self.addCleanup(t_cancel.unlink, missing_ok=True)
        res_cancel = stop_audit.evaluate_stop(self.base_payload(t_cancel))
        self.assertEqual(res_cancel.get("decision"), "continue")
        self.assertIn("have not run cargo clippy", res_cancel["reason"])
        self.assertIn("passing tests", res_cancel["reason"])

        # Still-running (no completion SYSTEM_MESSAGE yet)
        t_running = write_transcript(base_calls)
        self.addCleanup(t_running.unlink, missing_ok=True)
        res_running = stop_audit.evaluate_stop(self.base_payload(t_running))
        self.assertEqual(res_running.get("decision"), "continue")
        self.assertIn("have not run cargo clippy", res_running["reason"])
        self.assertIn("passing tests", res_running["reason"])

        # Passing background task
        t_ok = write_transcript(
            [
                *base_calls,
                {
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": (
                        'sender=conv-1/task-99 content=Task id "conv-1/task-99" finished with result:\n'
                        "Command exited with code 0.\n\ntest result: ok.\n"
                    ),
                },
            ]
        )
        self.addCleanup(t_ok.unlink, missing_ok=True)
        self.assertEqual(stop_audit.evaluate_stop(self.base_payload(t_ok)), {})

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
