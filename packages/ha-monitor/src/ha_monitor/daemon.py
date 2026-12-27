"""Orchestration loop for the two-tier HA anomaly monitor daemon."""

from __future__ import annotations

import asyncio
from collections import deque
from datetime import datetime
import hashlib
import logging
import signal
import time
from typing import Any

from ha_monitor.alerts import AlertManager, BenignClearanceTracker, NEVER_SUPPRESS_DOMAINS
from ha_monitor.coalescer import EpisodeCoalescer
from ha_monitor.config import MonitorConfig
from ha_monitor.filter import SemanticEvent, TelemetryFilter
from ha_monitor.state import ShadowState
from ha_monitor.tier1 import Tier1Verdict, Tier1Watcher
from ha_monitor.tier2 import (
    Tier2Investigator,
    archive_and_clean_conversation,
    sync_readonly_mcp_config,
)
from ha_monitor.watchdog import SyntheticWatchdog

logger = logging.getLogger(__name__)


def _build_components(
    config: MonitorConfig,
) -> tuple[Tier1Watcher, Tier2Investigator, AlertManager]:
    tier1 = Tier1Watcher(
        llama_url=config.llama_url,
        baseline_file=config.baseline_file,
        timeout_seconds=config.tier1_timeout_seconds,
    )
    tier2 = Tier2Investigator(
        agy_bin=config.agy_bin,
        workspace_dir=config.workspace_dir,
        settings_file=config.monitor_settings_file,
        schema_file=config.verdict_schema_file,
        tier2_model=config.tier2_model,
        audit_model=config.audit_model,
        timeout_seconds=config.tier2_timeout_seconds,
        audit_timeout_seconds=config.audit_timeout_seconds,
    )
    alerts = AlertManager(
        state_file=config.state_file,
        journal_file=config.journal_file,
        suggested_notes_file=config.suggested_notes_file,
        webhook_url_file=config.notify_webhook_url_file,
        baseline_file=config.baseline_file,
        cooldown_seconds=config.alert_cooldown_seconds,
        journal_max_bytes=config.journal_max_bytes,
    )
    return tier1, tier2, alerts


async def _run_tier2_escalation(
    config: MonitorConfig,
    events: list[SemanticEvent],
    context_summary: str,
    t1: Tier1Verdict,
    recent_list: list[str],
    shadow: ShadowState,
    tier2: Tier2Investigator,
    alerts: AlertManager,
    clearances: BenignClearanceTracker,
    recent_episodes: deque[str],
    now: float,
    tier2_semaphore: asyncio.Semaphore | None = None,
    in_flight_entities: dict[str, int] | None = None,
    tracked_entities: set[str] | None = None,
) -> None:
    try:
        if tier2_semaphore is not None:
            async with tier2_semaphore:
                t2 = await asyncio.to_thread(
                    tier2.investigate_escalation, events, context_summary, t1, recent_list
                )
        else:
            t2 = await asyncio.to_thread(
                tier2.investigate_escalation, events, context_summary, t1, recent_list
            )
    except Exception as exc:
        logger.error("Tier-2 investigation failed: %s", exc)
        recent_episodes.append(f"[tier2_error] {t1.reason or t1.note}")
        await asyncio.to_thread(
            alerts.append_journal,
            {
                "ts": now,
                "source": "tier2_error",
                "tier1_reason": t1.reason,
                "error": str(exc),
            },
        )
        return
    finally:
        if in_flight_entities is not None and tracked_entities:
            for eid in tracked_entities:
                remaining = in_flight_entities.get(eid, 0) - 1
                if remaining <= 0:
                    in_flight_entities.pop(eid, None)
                else:
                    in_flight_entities[eid] = remaining

    valid_entities = set(shadow.entities.keys())
    if not t2.alert:
        cleared_entities = {e.entity_id for e in events} | (
            set(t1.entities_of_interest) & valid_entities
        )
        clearance_note = t2.suggested_baseline_note or t2.title or t2.message[:160]
        clearances.record(cleared_entities, clearance_note, time.time())
        recent_episodes.append(f"[cleared_benign] {t2.title or clearance_note}")
    else:
        recent_episodes.append(f"[alert:{t2.severity}] {t2.title}")

    notified = await asyncio.to_thread(alerts.dispatch, t2, now, valid_entities)
    saved_transcript: str | None = None
    if not t2.alert and t2.conversation_id:
        saved = await asyncio.to_thread(
            archive_and_clean_conversation,
            config.agy_bin,
            t2.conversation_id,
            t2.fingerprint,
            config.transcripts_dir,
            None,
            config.max_saved_transcripts,
        )
        if saved is not None:
            saved_transcript = str(saved)
    logger.info(
        "Tier-2 verdict: alert=%s severity=%s fingerprint=%s notified=%s actions=%d",
        t2.alert,
        t2.severity,
        t2.fingerprint,
        notified,
        len(t2.proposed_actions),
    )
    await asyncio.to_thread(
        alerts.append_journal,
        {
            "ts": now,
            "source": "tier2_escalation",
            "tier1_reason": t1.reason,
            "alert": t2.alert,
            "severity": t2.severity,
            "fingerprint": t2.fingerprint,
            "title": t2.title,
            "message": t2.message,
            "evidence": t2.evidence,
            "proposed_actions": [
                {
                    "title": a.title,
                    "service": a.service,
                    "entity_id": a.entity_id,
                }
                for a in t2.proposed_actions
            ],
            "conversation_id": t2.conversation_id,
            "saved_transcript": saved_transcript,
            "notified": notified,
            "suggested_baseline_note": t2.suggested_baseline_note,
        },
    )


def _format_episode_summary(
    events: list[SemanticEvent], now: float, max_items: int = 4
) -> str:
    ts_val = events[-1].timestamp if events else now
    ts = datetime.fromtimestamp(ts_val).astimezone().strftime("%H:%M")
    parts: list[str] = []
    for ev in events[:max_items]:
        obj_id = ev.entity_id.split(".", 1)[1] if "." in ev.entity_id else ev.entity_id
        parts.append(f"{obj_id} ({ev.detail})")
    suffix = f" (+{len(events) - max_items} more)" if len(events) > max_items else ""
    return f"{ts} " + ", ".join(parts) + suffix


async def _process_episode(
    config: MonitorConfig,
    events: list[SemanticEvent],
    context_summary: str,
    shadow: ShadowState,
    tier1: Tier1Watcher,
    tier2: Tier2Investigator,
    alerts: AlertManager,
    clearances: BenignClearanceTracker,
    recent_episodes: deque[str],
    now: float,
    tier2_semaphore: asyncio.Semaphore | None = None,
    tier2_tasks: set[asyncio.Task[None]] | None = None,
    in_flight_entities: dict[str, int] | None = None,
) -> None:
    if not events:
        return

    active = alerts.active_fingerprints(now)
    recent_list = list(recent_episodes)
    cleared_notes = clearances.active_notes(now)

    try:
        t1 = await asyncio.to_thread(
            tier1.evaluate, events, context_summary, recent_list, active, cleared_notes
        )
    except Exception as exc:
        logger.warning("Tier-1 evaluation failed (%d events): %s", len(events), exc)
        await asyncio.to_thread(
            alerts.append_journal,
            {
                "ts": now,
                "source": "tier1_error",
                "event_count": len(events),
                "error": str(exc),
            },
        )
        return

    logger.info(
        "Tier-1 verdict: action=%s events=%d reason=%s",
        t1.action,
        len(events),
        t1.reason,
    )

    if t1.action == "ignore":
        recent_episodes.append(f"[ignore] {_format_episode_summary(events, now)}")
        return

    if t1.action == "escalate" and clearances.is_suppressed(
        events, t1.entities_of_interest, now
    ):
        logger.info(
            "Suppressing repeat Tier-1 escalation covered by recent Tier-2 benign clearance (entities=%s)",
            ",".join(sorted({e.entity_id for e in events})),
        )
        recent_episodes.append(f"[suppressed_benign] {t1.reason or t1.note}")
        await asyncio.to_thread(
            alerts.append_journal,
            {
                "ts": now,
                "source": "tier1_suppressed",
                "reason": t1.reason,
                "entities": sorted({e.entity_id for e in events}),
            },
        )
        return

    if t1.action == "log_watch":
        recent_episodes.append(f"[log_watch] {t1.reason or t1.note}")
        await asyncio.to_thread(
            alerts.append_journal,
            {
                "ts": now,
                "source": "tier1_watch",
                "reason": t1.reason,
                "note": t1.note,
                "entities": t1.entities_of_interest,
                "events": [
                    {
                        "entity_id": e.entity_id,
                        "kind": e.kind,
                        "detail": e.detail,
                    }
                    for e in events
                ],
            },
        )
        return

    event_entities = {ev.entity_id for ev in events if ev.entity_id}
    if (
        in_flight_entities is not None
        and not any(ev.urgent for ev in events)
        and event_entities
        and not any(
            eid.split(".", 1)[0] in NEVER_SUPPRESS_DOMAINS for eid in event_entities
        )
        and all(in_flight_entities.get(eid, 0) > 0 for eid in event_entities)
    ):
        logger.info(
            "Suppressing duplicate Tier-1 escalation while Tier-2 investigation is already in flight (entities=%s)",
            ",".join(sorted(event_entities)),
        )
        recent_episodes.append(f"[suppressed_inflight] {t1.reason or t1.note}")
        await asyncio.to_thread(
            alerts.append_journal,
            {
                "ts": now,
                "source": "tier1_suppressed",
                "reason": t1.reason,
                "entities": sorted(event_entities),
                "in_flight": True,
            },
        )
        return

    tracked_entities: set[str] = set()
    if in_flight_entities is not None:
        tracked_entities = event_entities
        for eid in tracked_entities:
            in_flight_entities[eid] = in_flight_entities.get(eid, 0) + 1

    coro = _run_tier2_escalation(
        config=config,
        events=events,
        context_summary=context_summary,
        t1=t1,
        recent_list=recent_list,
        shadow=shadow,
        tier2=tier2,
        alerts=alerts,
        clearances=clearances,
        recent_episodes=recent_episodes,
        now=now,
        tier2_semaphore=tier2_semaphore,
        in_flight_entities=in_flight_entities,
        tracked_entities=tracked_entities,
    )
    if tier2_tasks is not None:
        task = asyncio.create_task(coro)
        tier2_tasks.add(task)
        task.add_done_callback(tier2_tasks.discard)
    else:
        await coro


async def run_daemon(config: MonitorConfig) -> None:
    from ha_monitor.ws_client import run_websocket_loop

    if not config.ha_token_file.is_file():
        raise FileNotFoundError(f"HA token file missing: {config.ha_token_file}")
    token = config.ha_token_file.read_text(encoding="utf-8").strip()
    if not token:
        raise ValueError(f"HA token file is empty: {config.ha_token_file}")

    synced = sync_readonly_mcp_config(
        config.global_mcp_config_file, config.workspace_mcp_config_file
    )
    if synced:
        logger.info("Synced read-only MCP config to %s", config.workspace_mcp_config_file)
    else:
        logger.warning(
            "Global MCP config at %s did not contain ha-mcp; leaving workspace MCP config unchanged",
            config.global_mcp_config_file,
        )

    shadow = ShadowState()
    telemetry_filter = TelemetryFilter()
    watchdog = SyntheticWatchdog()
    coalescer = EpisodeCoalescer(
        quiet_seconds=config.episode_quiet_seconds,
        max_seconds=config.episode_max_seconds,
        urgent_flush_seconds=config.urgent_flush_seconds,
    )
    tier1, tier2, alerts = _build_components(config)
    clearances = BenignClearanceTracker(
        cooldown_seconds=config.tier2_benign_cooldown_seconds,
        context_ttl_seconds=config.tier2_clearance_ttl_seconds,
    )
    recent_episodes: deque[str] = deque(maxlen=5)
    stop_event = asyncio.Event()
    episode_queue: asyncio.Queue[tuple[list[SemanticEvent], str, float]] = asyncio.Queue()
    tier2_semaphore = asyncio.Semaphore(2)
    tier2_tasks: set[asyncio.Task[None]] = set()
    in_flight_entities: dict[str, int] = {}

    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        try:
            loop.add_signal_handler(sig, stop_event.set)
        except NotImplementedError:
            pass

    async def on_aliases(aliases: dict[str, tuple[str, ...]]) -> None:
        shadow.set_aliases(aliases)
        logger.info("Loaded entity registry aliases for %d entities", len(aliases))

    async def on_event(event: dict[str, Any], is_initial: bool) -> None:
        now = time.time()
        if is_initial:
            shadow.reset()
        changes = shadow.apply_event(event, now=now)
        if is_initial:
            # Seed numeric deadbands on initial sync and reconnect without emitting startup floods.
            for ch in changes:
                telemetry_filter.process(
                    ch, shadow.household_context(), known_entities=shadow.entities
                )
            logger.info("Initial entity sync complete (%d entities)", len(shadow.entities))
            return
        ctx = shadow.household_context()
        for ch in changes:
            if (
                ch.entity_id == "input_text.ha_monitor_feedback"
                and ch.new_state
                and ch.new_state != ch.old_state
                and ch.new_state not in ("unknown", "unavailable")
            ):
                fp = ch.new_state.split("|", 1)[0].strip()
                if fp:
                    learned = alerts.apply_learned_baseline(fp)
                    if learned:
                        logger.info(
                            "Learned baseline pattern for fingerprint=%s from feedback",
                            fp,
                        )
                        alerts.append_journal(
                            {
                                "ts": now,
                                "source": "baseline_learned",
                                "fingerprint": fp,
                                "note": learned,
                            }
                        )
                continue
            semantic = telemetry_filter.process(ch, ctx, known_entities=shadow.entities)
            if semantic is not None:
                coalescer.add(semantic, now)

    async def scheduler_task() -> None:
        last_watchdog = time.time()
        while not stop_event.is_set():
            now = time.time()
            if now - last_watchdog >= config.watchdog_interval_seconds:
                last_watchdog = now
                for synth in watchdog.scan(shadow, now):
                    coalescer.add(synth, now)
            if coalescer.should_flush(now):
                episode = coalescer.flush(now)
                if episode:
                    snapshot = shadow.build_context_summary(now)
                    await episode_queue.put((episode, snapshot, now))
            await asyncio.sleep(0.5)

    async def worker_task() -> None:
        while not stop_event.is_set() or not episode_queue.empty():
            try:
                episode, context_summary, flush_now = await asyncio.wait_for(
                    episode_queue.get(), timeout=0.5
                )
            except asyncio.TimeoutError:
                continue
            await _process_episode(
                config=config,
                events=episode,
                context_summary=context_summary,
                shadow=shadow,
                tier1=tier1,
                tier2=tier2,
                alerts=alerts,
                clearances=clearances,
                recent_episodes=recent_episodes,
                now=flush_now,
                tier2_semaphore=tier2_semaphore,
                tier2_tasks=tier2_tasks,
                in_flight_entities=in_flight_entities,
            )
            episode_queue.task_done()

    tasks = [
        asyncio.create_task(
            run_websocket_loop(
                ws_url=config.ha_websocket_url,
                token=token,
                on_event=on_event,
                stop_event=stop_event,
                on_aliases=on_aliases,
            )
        ),
        asyncio.create_task(scheduler_task()),
        asyncio.create_task(worker_task()),
    ]
    await stop_event.wait()
    all_tasks = tasks + list(tier2_tasks)
    for task in all_tasks:
        task.cancel()
    await asyncio.gather(*all_tasks, return_exceptions=True)


def run_audit(config: MonitorConfig) -> int:
    sync_readonly_mcp_config(
        config.global_mcp_config_file, config.workspace_mcp_config_file
    )
    _, tier2, alerts = _build_components(config)
    now = time.time()
    journal_excerpt = alerts.read_audit_journal_summary(max_lines=100)
    active = alerts.active_fingerprints(now)
    verdict = tier2.run_deep_audit(journal_excerpt, active)
    notified = alerts.dispatch(verdict, now)
    saved_transcript: str | None = None
    if not verdict.alert and verdict.conversation_id:
        saved = archive_and_clean_conversation(
            config.agy_bin,
            verdict.conversation_id,
            verdict.fingerprint,
            config.transcripts_dir,
            None,
            config.max_saved_transcripts,
        )
        if saved is not None:
            saved_transcript = str(saved)
    alerts.append_journal(
        {
            "ts": now,
            "source": "deep_audit",
            "alert": verdict.alert,
            "severity": verdict.severity,
            "fingerprint": verdict.fingerprint,
            "title": verdict.title,
            "message": verdict.message,
            "evidence": verdict.evidence,
            "conversation_id": verdict.conversation_id,
            "saved_transcript": saved_transcript,
            "notified": notified,
            "suggested_baseline_note": verdict.suggested_baseline_note,
        }
    )
    logger.info(
        "Deep audit complete: alert=%s severity=%s fingerprint=%s notified=%s",
        verdict.alert,
        verdict.severity,
        verdict.fingerprint,
        notified,
    )
    return 0


def run_baseline_review(config: MonitorConfig, force: bool = False) -> int:
    _, tier2, alerts = _build_components(config)
    suggested_notes = alerts.read_suggested_notes()
    if not suggested_notes:
        logger.info("No suggested baseline notes to review")
        return 0

    digest = hashlib.sha256("\n".join(suggested_notes).encode("utf-8")).hexdigest()
    if not force and digest == alerts.last_reviewed_notes_hash():
        logger.info("Suggested baseline notes unchanged since last review; skipping")
        return 0

    curator_id = ""
    if config.curator_conversation_id_file.is_file():
        curator_id = config.curator_conversation_id_file.read_text(encoding="utf-8").strip()

    baseline_text = ""
    if config.baseline_file.is_file():
        baseline_text = config.baseline_file.read_text(encoding="utf-8").strip()

    conv_id, _ = tier2.run_baseline_review(
        baseline_text=baseline_text,
        suggested_notes=suggested_notes,
        conversation_id=curator_id or None,
        model=config.curator_model,
    )
    if conv_id and conv_id != curator_id:
        config.curator_conversation_id_file.parent.mkdir(parents=True, exist_ok=True)
        config.curator_conversation_id_file.write_text(f"{conv_id}\n", encoding="utf-8")

    alerts.record_reviewed_notes_hash(digest)
    count = len(suggested_notes)
    noun = "note" if count == 1 else "notes"
    notified = alerts.send_info_nudge(
        fingerprint="baseline_review",
        title=f"Baseline Review Ready ({count} {noun})",
        message=(
            f"Curated {count} new suggested baseline {noun} in Antigravity conversation "
            "'HA Baseline Curator'. Open Antigravity to approve or discard."
        ),
    )
    alerts.append_journal(
        {
            "ts": time.time(),
            "source": "baseline_review",
            "note_count": count,
            "conversation_id": conv_id,
            "notified": notified,
        }
    )
    logger.info(
        "Baseline review posted to conversation=%s (%d %s, notified=%s)",
        conv_id,
        count,
        noun,
        notified,
    )
    return 0
