"""Tier-2 deep investigator invoking read-only headless Antigravity CLI (`agy -p`)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass, field
import json
import logging
import os
from pathlib import Path
import re
import shutil
import subprocess
import time
from typing import Any

from ha_monitor.filter import SemanticEvent
from ha_monitor.tier1 import Tier1Verdict, format_episode

logger = logging.getLogger(__name__)

READONLY_MCP_TOOLS = [
    "ha_get_skill_guide",
    "ha_eval_template",
    "ha_get_state",
    "ha_get_entity",
    "ha_get_device",
    "ha_get_integration",
    "ha_list_floors_areas",
    "ha_list_services",
    "ha_search",
    "ha_get_history",
    "ha_get_logs",
    "ha_get_automation_traces",
    "ha_get_system_health",
    "ha_get_overview",
    "ha_get_camera_image",
    "ha_get_todo",
    "ha_get_app",
    "ha_get_hacs_info",
    "ha_get_zone",
    "ha_list_files",
    "ha_read_file",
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
]

EAGER_MCP_TOOLS = (
    "ha_eval_template",
    "ha_get_state",
    "ha_search",
    "ha_get_history",
    "ha_get_logs",
)

VALID_SEVERITIES = frozenset({"none", "info", "warning", "critical"})


@dataclass(frozen=True)
class ProposedAction:
    title: str
    service: str
    entity_id: str


@dataclass(frozen=True)
class Tier2Verdict:
    alert: bool
    severity: str
    fingerprint: str
    title: str
    message: str
    evidence: list[str]
    suggested_baseline_note: str = ""
    proposed_actions: list[ProposedAction] = field(default_factory=list)
    raw_status: str = ""
    conversation_id: str = ""


def sync_readonly_mcp_config(global_mcp_path: Path, workspace_mcp_path: Path) -> bool:
    """Derive a read-only workspace .agents/mcp_config.json from global ha-mcp config."""
    if not global_mcp_path.is_file():
        return False
    raw = json.loads(global_mcp_path.read_text(encoding="utf-8"))
    servers = raw.get("mcpServers")
    if not isinstance(servers, dict) or "ha-mcp" not in servers:
        return False

    source = servers["ha-mcp"]
    if not isinstance(source, dict):
        return False

    filtered: dict[str, Any] = {}
    for key in ("serverUrl", "url", "headers", "oauth", "timeoutSeconds"):
        if key in source:
            filtered[key] = source[key]

    filtered["enabledTools"] = list(READONLY_MCP_TOOLS)
    filtered["tools"] = {name: {"eager": True} for name in EAGER_MCP_TOOLS}

    payload = {"mcpServers": {"ha-mcp": filtered}}
    workspace_mcp_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = workspace_mcp_path.with_suffix(".json.tmp")
    fd = os.open(tmp_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(payload, handle, indent=2)
            handle.write("\n")
        os.replace(tmp_path, workspace_mcp_path)
    finally:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
    return True


def _extract_json_object(text: str) -> dict[str, Any] | None:
    stripped = text.strip()
    if not stripped:
        return None
    try:
        parsed = json.loads(stripped)
        if isinstance(parsed, dict):
            return parsed
    except json.JSONDecodeError:
        pass
    fence_match = re.search(r"```(?:json)?\s*(\{.*?\})\s*```", stripped, re.DOTALL)
    if fence_match:
        try:
            parsed = json.loads(fence_match.group(1))
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass
    start = stripped.find("{")
    end = stripped.rfind("}")
    if start != -1 and end > start:
        try:
            parsed = json.loads(stripped[start : end + 1])
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass
    return None


def parse_agy_output(raw_stdout: str) -> Tier2Verdict:
    envelope = json.loads(raw_stdout)
    status = str(envelope.get("status", ""))
    if status != "SUCCESS":
        err = str(envelope.get("error", f"agy exited with status={status!r}"))
        raise RuntimeError(f"Tier-2 agy run failed: {err}")

    data = envelope.get("structured_output")
    if not isinstance(data, dict):
        data = _extract_json_object(str(envelope.get("response", "")))
    if not isinstance(data, dict):
        raise ValueError("Tier-2 agy response did not contain valid structured JSON")

    severity = str(data.get("severity", "none")).strip().lower()
    if severity not in VALID_SEVERITIES:
        severity = "info" if data.get("alert") else "none"

    evidence = data.get("evidence")
    if not isinstance(evidence, list):
        evidence = []

    raw_actions = data.get("proposed_actions")
    proposed_actions: list[ProposedAction] = []
    if isinstance(raw_actions, list):
        for item in raw_actions:
            if not isinstance(item, dict):
                continue
            title = str(item.get("title", "")).strip()
            service = str(item.get("service", "")).strip()
            entity_id = str(item.get("entity_id", "")).strip()
            if title and service and entity_id:
                proposed_actions.append(
                    ProposedAction(title=title, service=service, entity_id=entity_id)
                )

    return Tier2Verdict(
        alert=bool(data.get("alert", False)),
        severity=severity,
        fingerprint=str(data.get("fingerprint", "unknown_anomaly")).strip() or "unknown_anomaly",
        title=str(data.get("title", "Home Assistant Anomaly")).strip(),
        message=str(data.get("message", "")).strip(),
        evidence=[str(item) for item in evidence],
        suggested_baseline_note=str(data.get("suggested_baseline_note", "")).strip(),
        proposed_actions=proposed_actions,
        raw_status=status,
        conversation_id=str(envelope.get("conversation_id", "")).strip(),
    )


def archive_and_clean_conversation(
    agy_bin: str,
    conversation_id: str,
    fingerprint: str,
    transcripts_dir: Path,
    brain_dir: Path | None = None,
    max_files: int = 100,
    run_fn: Callable[[list[str], Path, float], subprocess.CompletedProcess[str]] | None = None,
) -> Path | None:
    """Copy a benign Tier-2 transcript to disk, prune old copies, and remove it from agy's sidebar."""
    if not conversation_id:
        return None
    base_brain = brain_dir or (Path.home() / ".gemini" / "antigravity-cli" / "brain")
    src = base_brain / conversation_id / ".system_generated" / "logs" / "transcript.jsonl"
    saved_path: Path | None = None
    if src.is_file():
        transcripts_dir.mkdir(parents=True, exist_ok=True)
        safe_fp = re.sub(r"[^a-zA-Z0-9._-]+", "_", fingerprint).strip("_")[:60] or "tier2"
        stamp = time.strftime("%Y%m%d-%H%M%S", time.gmtime())
        dest = transcripts_dir / f"{stamp}-{safe_fp}-{conversation_id[:8]}.jsonl"
        shutil.copy2(src, dest)
        saved_path = dest
        if max_files > 0:
            existing = sorted(
                transcripts_dir.glob("*.jsonl"),
                key=lambda p: (p.stat().st_mtime, p.name),
            )
            for stale in existing[:-max_files]:
                stale.unlink(missing_ok=True)

    runner = run_fn or _default_run_subprocess
    try:
        res = runner(
            [agy_bin, "conversations", "clean", "--yes", conversation_id],
            transcripts_dir if transcripts_dir.is_dir() else Path.home(),
            30.0,
        )
        if res.returncode != 0:
            logger.warning(
                "Failed to clean benign conversation %s (rc=%d): %s",
                conversation_id,
                res.returncode,
                (res.stderr or res.stdout)[:200],
            )
    except Exception as exc:
        logger.warning("Failed to clean benign conversation %s: %s", conversation_id, exc)
    return saved_path


# Linux MAX_ARG_STRLEN is 131,072 bytes per single argv string; stay well below it.
MAX_ARGV_PROMPT_BYTES = 96_000


def _clamp_prompt_bytes(prompt: str, max_bytes: int = MAX_ARGV_PROMPT_BYTES) -> str:
    encoded = prompt.encode("utf-8")
    if len(encoded) <= max_bytes:
        return prompt
    notice = "\n\n[... prompt truncated to stay within OS argv size limit ...]"
    notice_bytes = notice.encode("utf-8")
    if max_bytes <= len(notice_bytes):
        return notice_bytes[: max(0, max_bytes)].decode("utf-8", errors="ignore")
    budget = max_bytes - len(notice_bytes)
    trimmed = encoded[:budget].decode("utf-8", errors="ignore").rstrip()
    return trimmed + notice


def _default_run_subprocess(
    args: list[str], cwd: Path, timeout_seconds: float
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        args,
        cwd=str(cwd),
        capture_output=True,
        text=True,
        timeout=timeout_seconds,
        check=False,
    )


class Tier2Investigator:
    """Runs isolated, read-only headless `agy -p` investigations."""

    def __init__(
        self,
        agy_bin: str,
        workspace_dir: Path,
        settings_file: Path,
        schema_file: Path,
        tier2_model: str = "gemini-4-neon-medium",
        audit_model: str = "gemini-4-neon-high",
        timeout_seconds: float = 180.0,
        audit_timeout_seconds: float = 600.0,
        run_fn: Callable[[list[str], Path, float], subprocess.CompletedProcess[str]] | None = None,
    ) -> None:
        self.agy_bin = agy_bin
        self.workspace_dir = workspace_dir
        self.settings_file = settings_file
        self.schema_file = schema_file
        self.tier2_model = tier2_model
        self.audit_model = audit_model
        self.timeout_seconds = timeout_seconds
        self.audit_timeout_seconds = audit_timeout_seconds
        self._run_fn = run_fn or _default_run_subprocess

    def _invoke(
        self,
        prompt: str,
        model: str,
        timeout_seconds: float | None = None,
    ) -> Tier2Verdict:
        effective_timeout = (
            self.timeout_seconds if timeout_seconds is None else timeout_seconds
        )
        safe_prompt = _clamp_prompt_bytes(prompt)
        if safe_prompt != prompt:
            logger.warning(
                "Truncated Tier-2 prompt from %d to %d UTF-8 bytes for argv safety",
                len(prompt.encode("utf-8")),
                len(safe_prompt.encode("utf-8")),
            )
        cmd = [
            self.agy_bin,
            "-p",
            safe_prompt,
            "--model",
            model,
            "--settings",
            str(self.settings_file),
            "--output-format",
            "json",
            "--json-schema",
            str(self.schema_file),
            "--print-timeout",
            f"{int(effective_timeout)}s",
        ]
        result = self._run_fn(cmd, self.workspace_dir, effective_timeout + 30.0)
        if result.returncode != 0:
            raise RuntimeError(
                f"agy failed (rc={result.returncode}): {(result.stderr or result.stdout)[:400]}"
            )
        return parse_agy_output(result.stdout)

    def investigate_escalation(
        self,
        events: list[SemanticEvent],
        context_summary: str,
        tier1_verdict: Tier1Verdict,
        recent_episodes: list[str],
    ) -> Tier2Verdict:
        entities_hint = ", ".join(tier1_verdict.entities_of_interest) or "none listed"
        recent_block = (
            "\n".join(f"- {item}" for item in recent_episodes)
            if recent_episodes
            else "(none)"
        )
        prompt = (
            "Investigate this Tier-1 Home Assistant escalation and determine whether it is a "
            "real anomaly worth alerting the homeowner about.\n"
            "First read `home-baseline.md` if needed, then verify using read-only ha-mcp tools "
            "(ha_get_history, ha_get_logs, ha_get_automation_traces, ha_config_get_automation, ha_eval_template, ha_get_state, "
            "ha_get_entity, ha_get_device). "
            "Only call strictly read-only ha-mcp tools (ha_get_*, ha_list_*, ha_search, ha_eval_template, ha_config_get_*, ha_config_list_*, ha_read_file); never call ha_manage_* or mutating tools (they are permission-denied and abort the run). "
            "If this turns out to be benign or expected, set alert=false, severity='none', "
            "proposed_actions=[], and propose a concise one-line `suggested_baseline_note` so Tier 1 stops escalating it (for autonomous, thermostatic, or scheduled systems, state them as state-independent — do NOT qualify them with 'while Asleep', 'while Awake', or time of day).\n"
            "In user-facing title and message text, refer to power circuits and devices by their human-recognizable alias or load name from home-baseline.md / the entity registry rather than bare clamp numbers (e.g., 'Kitchen GFCI / Peninsula circuit' instead of 'CT Clamp 3').\n"
            "When alert=true, you may include up to 2 `proposed_actions` (short <=20 char `title`, "
            "`service`, and exact `entity_id`) ONLY from these safe-direction services when one-tap "
            "remediation directly helps: cover.close_cover, lock.lock, light.turn_off, switch.turn_off, "
            "fan.turn_off, media_player.turn_off, climate.turn_off, vacuum.return_to_base; otherwise use []. "
            "Also include a concise `suggested_baseline_note` describing the pattern in case the homeowner "
            "taps 'Normal (Learn)'.\n\n"
            f"## Tier-1 Escalation\n"
            f"- Reason: {tier1_verdict.reason}\n"
            f"- Note: {tier1_verdict.note}\n"
            f"- Entities of interest: {entities_hint}\n\n"
            f"## Current Home Snapshot\n{context_summary}\n\n"
            f"## Recent Episode Summaries\n{recent_block}\n\n"
            f"## Episode Events\n{format_episode(events)}\n"
        )
        return self._invoke(prompt, self.tier2_model)

    def run_deep_audit(
        self, journal_excerpt: str, active_alerts: list[str]
    ) -> Tier2Verdict:
        alerts_block = ", ".join(active_alerts) if active_alerts else "none"
        prompt = (
            "Run the scheduled deep audit of the Home Assistant installation.\n"
            "Read `home-baseline.md`, inspect `ha_get_logs(source='system')`, "
            "`ha_get_logs(source='error_log', structured=True)`, and relevant 7-day trends via "
            "`ha_get_history(source='statistics', ...)`, and review the recent Tier-1 watch journal below.\n"
            "Only call strictly read-only ha-mcp tools (ha_get_*, ha_list_*, ha_search, ha_eval_template, ha_config_get_*, ha_config_list_*, ha_read_file); never call ha_manage_* (e.g. ha_manage_backup, ha_manage_updates) or any mutating tool, as they are permission-denied and abort this run.\n"
            "Look for slow-burn anomalies, repeating integration errors, sensor drift/flatlines, "
            "unusual energy creep, or automation gaps that haven't been automated yet.\n"
            "In user-facing title and message text, refer to power circuits and devices by their human-recognizable alias or load name from home-baseline.md / the entity registry (e.g., 'Kitchen GFCI / Peninsula circuit' instead of bare 'CT Clamp 3').\n"
            "Set alert=true (severity='info' for digest/recommendations, 'warning' for real issues needing attention) "
            "only if there is something actionable to surface. Include `proposed_actions` (max 2, safe-direction "
            "services only: cover.close_cover, lock.lock, light.turn_off, switch.turn_off, fan.turn_off, "
            "media_player.turn_off, climate.turn_off, vacuum.return_to_base) only if immediately helpful, else [].\n\n"
            f"## Active Monitor Alerts\n{alerts_block}\n\n"
            f"## Recent Watch Journal\n{journal_excerpt or '(empty)'}\n"
        )
        return self._invoke(
            prompt, self.audit_model, timeout_seconds=self.audit_timeout_seconds
        )

    def run_baseline_review(
        self,
        baseline_text: str,
        suggested_notes: list[str],
        conversation_id: str | None = None,
        model: str = "gemini-4-neon-low",
    ) -> tuple[str, str]:
        """Post a deduplicated, safety-checked baseline curation proposal into an agy conversation."""
        staged_block = "\n".join(suggested_notes)
        prompt = (
            "Review these newly staged Tier-2 Home Assistant baseline suggestions against the current "
            "`home-baseline.md` below. Do NOT edit any files or call any tools during this automated pass.\n"
            "Your job:\n"
            "1. Deduplicate overlapping suggestions and drop any already covered by `home-baseline.md`.\n"
            "2. Flag any suggestion that looks overly broad or suppresses safety/security domains "
            "(`lock`, `cover`, `alarm_control_panel`, `moisture`, `smoke`, `gas`).\n"
            "3. Present a concise numbered list of clean candidate rules ready to merge into "
            "`/var/lib/antigravity/home/ha-monitor/workspace/home-baseline.md`, and tell the user they "
            "can reply with which numbers to approve/merge (e.g., `approve 1, 2; drop 3`) or `approve all`.\n\n"
            f"## Current home-baseline.md\n{baseline_text or '(empty)'}\n\n"
            f"## Staged suggested-baseline-notes.md\n{staged_block}\n"
        )

        safe_prompt = _clamp_prompt_bytes(prompt)
        if safe_prompt != prompt:
            logger.warning(
                "Truncated Tier-2 prompt from %d to %d UTF-8 bytes for argv safety",
                len(prompt.encode("utf-8")),
                len(safe_prompt.encode("utf-8")),
            )

        def _run(resume_id: str | None) -> subprocess.CompletedProcess[str]:
            cmd = [
                self.agy_bin,
                "-p",
                safe_prompt,
                "--model",
                model,
                "--settings",
                str(self.settings_file),
                "--output-format",
                "json",
                "--print-timeout",
                f"{int(self.timeout_seconds)}s",
            ]
            if resume_id:
                cmd.extend(["--resume", resume_id])
            return self._run_fn(cmd, self.workspace_dir, self.timeout_seconds + 30.0)

        result = _run(conversation_id)
        if result.returncode != 0 and conversation_id:
            result = _run(None)
        if result.returncode != 0:
            raise RuntimeError(
                f"agy baseline review failed (rc={result.returncode}): "
                f"{(result.stderr or result.stdout)[:400]}"
            )
        envelope = json.loads(result.stdout)
        status = str(envelope.get("status", ""))
        if status != "SUCCESS":
            err = str(envelope.get("error", f"agy exited with status={status!r}"))
            raise RuntimeError(f"agy baseline review failed: {err}")
        returned_id = str(envelope.get("conversation_id", "")).strip() or (conversation_id or "")
        response_text = str(envelope.get("response", "")).strip()
        return returned_id, response_text
