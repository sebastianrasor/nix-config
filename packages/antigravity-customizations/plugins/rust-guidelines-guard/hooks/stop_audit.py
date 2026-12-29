#!/usr/bin/env python3
"""Stop hook reminding execution turns to consult rust-docs and verify Rust edits."""

from __future__ import annotations

import json
import re
import shlex
import sys
from pathlib import Path
from typing import Any

WRITE_TOOLS = frozenset({"write_file", "write_to_file"})
EDIT_TOOLS = frozenset({"edit_file", "replace_file_content", "multi_replace_file_content"})
READ_TOOLS = frozenset({"read_file", "view_file"})
PATH_KEYS = ("Path", "TargetFile", "AbsolutePath", "file_path", "path")
CMD_KEYS = ("CommandLine", "command")
EDIT_TEXT_KEYS = ("Replacement", "Target", "ReplacementContent")
GUIDELINE_DOC_SUFFIXES = (
    "rust-guidelines/SKILL.md",
    "rust-guidelines/references/TOC.md",
)
NON_TEST_NIX_CHECKS = frozenset({"formatting", "statix", "deploy-iroh-eval"})
NONZERO_EXIT_RE = re.compile(r"^Command exited with code (?!0\b)\d+\.", re.MULTILINE)
BG_TASK_RE = re.compile(r"Tool is running as a background task with task id:\s*(\S+)")
TASK_FINISH_RE = re.compile(r'Task id "([^"]+)" finished with result:\n(.*)', re.DOTALL)
TASK_CANCEL_RE = re.compile(r'Task id "([^"]+)" was canceled with result:')


def decode_arg(value: Any) -> str:
    """Decode Antigravity transcript tool args (which may be JSON-quoted strings)."""
    if not isinstance(value, str):
        return ""
    if value.startswith('"'):
        try:
            parsed = json.loads(value)
        except json.JSONDecodeError:
            return value
        if isinstance(parsed, str):
            return parsed
    return value


def first_arg(args: dict[str, Any], keys: tuple[str, ...]) -> str:
    for key in keys:
        if key in args:
            decoded = decode_arg(args[key])
            if decoded:
                return decoded
    return ""


def is_rust_path(path: str) -> bool:
    normalized = path.replace("\\", "/").strip()
    if not normalized:
        return False
    return normalized.endswith(".rs") or Path(normalized).name == "Cargo.toml"


def short_label(path: str) -> str:
    parts = Path(path.replace("\\", "/")).parts
    if len(parts) >= 2:
        return "/".join(parts[-2:])
    return parts[-1] if parts else path


def classify_verification(cmd: str) -> tuple[bool, bool]:
    """Return (has_lint, has_test) for a verification shell command."""
    if "nix flake check" in cmd:
        return True, True

    has_lint = "cargo clippy" in cmd
    has_test = "cargo test" in cmd or "cargo nextest" in cmd

    if "nix build" in cmd:
        try:
            tokens = shlex.split(cmd)
        except ValueError:
            tokens = cmd.split()
        for tok in tokens:
            if "#" not in tok:
                continue
            attr = tok.split("#", 1)[1].strip("'\"")
            if not attr:
                continue
            leaf = attr.rsplit(".", 1)[-1]
            if "clippy" in leaf:
                has_lint = True
            elif (
                not leaf.endswith("-rustfmt")
                and leaf != "rustfmt"
                and leaf not in NON_TEST_NIX_CHECKS
            ):
                has_test = True

    return has_lint, has_test


def collect_task_outcomes(entries: list[dict[str, Any]]) -> dict[str, bool]:
    """Map background task IDs to whether their SYSTEM_MESSAGE completion exited cleanly."""
    outcomes: dict[str, bool] = {}
    for entry in entries:
        if entry.get("type") != "SYSTEM_MESSAGE":
            continue
        content = entry.get("content")
        if not isinstance(content, str):
            continue
        if cancel := TASK_CANCEL_RE.search(content):
            outcomes[cancel.group(1)] = False
        elif finish := TASK_FINISH_RE.search(content):
            outcomes[finish.group(1)] = not bool(NONZERO_EXIT_RE.search(finish.group(2)))
    return outcomes


def tool_call_succeeded(
    entries: list[dict[str, Any]],
    planner_idx: int,
    tc_offset: int,
    task_outcomes: dict[str, bool],
) -> bool:
    """Return False when the paired GENERIC step or background task failed, canceled, or is still running."""
    result_idx = planner_idx + 1 + tc_offset
    if result_idx >= len(entries):
        return True
    result = entries[result_idx]
    if result.get("type") != "GENERIC":
        return True
    if result.get("status") == "ERROR":
        return False
    content = result.get("content") if isinstance(result.get("content"), str) else ""
    if bg := BG_TASK_RE.search(content):
        return task_outcomes.get(bg.group(1), False)
    if result.get("status") == "RUNNING":
        return False
    if NONZERO_EXIT_RE.search(content):
        return False
    return True


def evaluate_stop(payload: dict[str, Any]) -> dict[str, Any]:
    """Return a Stop-hook JSON response; empty dict allows stopping."""
    if payload.get("continuationActive"):
        return {}
    if payload.get("fullyIdle") is False:
        return {}
    reason = payload.get("terminationReason")
    if reason is not None and reason != "NO_TOOL_CALL":
        return {}

    transcript_raw = payload.get("transcriptPath")
    if not isinstance(transcript_raw, str) or not transcript_raw:
        return {}
    transcript_path = Path(transcript_raw)
    if not transcript_path.is_file():
        return {}

    entries: list[dict[str, Any]] = []
    with transcript_path.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(entry, dict):
                entries.append(entry)

    task_outcomes = collect_task_outcomes(entries)
    modified_files: list[str] = []
    rust_edit_count = 0
    non_trivial_rust_edit = False
    last_rust_edit_idx = -1
    last_clippy_idx = -1
    last_test_idx = -1
    consulted_in_phase = False
    call_idx = 0

    def reset_phase() -> None:
        nonlocal modified_files, rust_edit_count, non_trivial_rust_edit
        nonlocal last_rust_edit_idx, last_clippy_idx, last_test_idx, consulted_in_phase
        modified_files = []
        rust_edit_count = 0
        non_trivial_rust_edit = False
        last_rust_edit_idx = -1
        last_clippy_idx = -1
        last_test_idx = -1
        consulted_in_phase = False

    def record_file(path: str) -> None:
        label = short_label(path)
        if label not in modified_files:
            modified_files.append(label)

    for entry_idx, entry in enumerate(entries):
        if entry.get("type") == "USER_INPUT":
            reset_phase()
            continue

        tool_calls = entry.get("tool_calls")
        if not isinstance(tool_calls, list):
            continue

        for tc_offset, call in enumerate(tool_calls):
            if not isinstance(call, dict):
                continue
            call_idx += 1
            name = call.get("name")
            args = call.get("args")
            if not isinstance(args, dict):
                args = {}

            if name == "exit_plan_mode":
                reset_phase()
                continue

            if name in WRITE_TOOLS:
                target = first_arg(args, PATH_KEYS)
                if is_rust_path(target):
                    record_file(target)
                    non_trivial_rust_edit = True
                    last_rust_edit_idx = call_idx
            elif name in EDIT_TOOLS:
                target = first_arg(args, PATH_KEYS)
                if is_rust_path(target):
                    record_file(target)
                    rust_edit_count += 1
                    last_rust_edit_idx = call_idx
                    if (
                        rust_edit_count >= 2
                        or name == "multi_replace_file_content"
                        or any("\n" in decode_arg(args.get(k)) for k in EDIT_TEXT_KEYS)
                    ):
                        non_trivial_rust_edit = True
            elif name in READ_TOOLS:
                target = first_arg(args, PATH_KEYS).replace("\\", "/")
                if target.endswith(GUIDELINE_DOC_SUFFIXES):
                    consulted_in_phase = True
            elif name == "run_command":
                cmd = first_arg(args, CMD_KEYS)
                if not tool_call_succeeded(entries, entry_idx, tc_offset, task_outcomes):
                    continue
                if "rust-docs" in cmd:
                    consulted_in_phase = True
                has_lint, has_test = classify_verification(cmd)
                if has_lint:
                    last_clippy_idx = call_idx
                if has_test:
                    last_test_idx = call_idx

    if not non_trivial_rust_edit:
        return {}

    missing: list[str] = []
    if not consulted_in_phase:
        missing.append(
            "did not consult rust-docs (or reload rust-guidelines/SKILL.md) during this implementation phase"
        )
    if last_clippy_idx < last_rust_edit_idx:
        missing.append("have not run cargo clippy (or nix flake check) since the last Rust edit")
    if last_test_idx < last_rust_edit_idx:
        missing.append("have not run passing tests (cargo test / cargo nextest / nix check) since the last Rust edit")

    if not missing:
        return {}

    files_summary = ", ".join(modified_files[:6])
    if len(modified_files) > 6:
        files_summary += f" (+{len(modified_files) - 6} more)"

    missing_summary = "; ".join(missing)
    return {
        "decision": "continue",
        "reason": (
            f"Rust guidelines guard: you modified Rust files in this phase ({files_summary}) "
            f"and {missing_summary}. Before finishing: "
            "(1) read back your actual .rs/Cargo.toml diff, "
            "(2) query `rust-docs` "
            "for any API, type, error-handling, or idiom decisions introduced during implementation, "
            "(3) audit C-CUSTOM-TYPE (no adjacent/opaque bools), C-DEBUG, anyhow {err:#} chains, "
            "lint suppressions, crate/macro reuse, and sibling Cargo.toml lints (pedantic/nursery), "
            "(4) verify with cargo fmt --check, cargo clippy --all-targets, and cargo test (or cargo nextest run), and "
            "(5) briefly list materially applied guideline IDs in your summary."
        ),
    }


def main() -> int:
    try:
        payload = json.load(sys.stdin)
        if not isinstance(payload, dict):
            result: dict[str, Any] = {}
        else:
            result = evaluate_stop(payload)
    except Exception:
        result = {}
    json.dump(result, sys.stdout)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
