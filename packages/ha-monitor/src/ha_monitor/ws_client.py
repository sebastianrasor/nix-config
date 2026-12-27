"""Home Assistant outbound WebSocket client using subscribe_entities."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable
import logging
from typing import Any

logger = logging.getLogger(__name__)


def extract_entity_aliases(
    registry_entries: list[dict[str, Any]],
) -> dict[str, tuple[str, ...]]:
    """Extract ordered, deduplicated non-empty voice aliases per entity_id."""
    result: dict[str, tuple[str, ...]] = {}
    for entry in registry_entries:
        if not isinstance(entry, dict):
            continue
        entity_id = entry.get("entity_id")
        raw_aliases = entry.get("aliases")
        if not isinstance(entity_id, str) or not entity_id or not isinstance(raw_aliases, list):
            continue
        cleaned: list[str] = []
        seen: set[str] = set()
        for alias in raw_aliases:
            if not isinstance(alias, str):
                continue
            text = alias.strip()
            if text and text not in seen:
                seen.add(text)
                cleaned.append(text)
        if cleaned:
            result[entity_id] = tuple(cleaned)
    return result


def _should_refresh_aliases(event: dict[str, Any]) -> bool:
    ev_data = event.get("data")
    if not isinstance(ev_data, dict):
        return False
    action = ev_data.get("action")
    if action in ("create", "remove"):
        return True
    if action == "update":
        if "old_entity_id" in ev_data:
            return True
        changes = ev_data.get("changes")
        if isinstance(changes, dict) and ("aliases" in changes or "entity_id" in changes):
            return True
    return False


async def _drive_ws_session(
    ws: Any,
    token: str,
    on_event: Callable[[dict[str, Any], bool], Awaitable[None]],
    stop_event: asyncio.Event,
    on_aliases: Callable[[dict[str, tuple[str, ...]]], Awaitable[None]] | None = None,
    *,
    text_msg_type: Any = "TEXT",
    closed_msg_types: tuple[Any, ...] = ("CLOSED", "ERROR"),
) -> None:
    """Authenticate, sync/watch entity registry aliases, and stream subscribe_entities diffs."""
    auth_prompt = await ws.receive_json()
    if auth_prompt.get("type") != "auth_required":
        raise RuntimeError(f"Unexpected greeting: {auth_prompt}")

    await ws.send_json({"type": "auth", "access_token": token})
    auth_reply = await ws.receive_json()
    if auth_reply.get("type") != "auth_ok":
        raise RuntimeError(f"WebSocket auth failed: {auth_reply}")

    next_id = 1
    registry_sub_id: int | None = None
    pending_registry_req_id: int | None = None
    registry_refresh_queued = False

    async def _await_result(expected_id: int) -> dict[str, Any]:
        nonlocal registry_refresh_queued
        while True:
            msg = await ws.receive_json()
            if msg.get("type") == "result" and msg.get("id") == expected_id:
                return msg
            if (
                registry_sub_id is not None
                and msg.get("type") == "event"
                and msg.get("id") == registry_sub_id
                and isinstance(msg.get("event"), dict)
                and _should_refresh_aliases(msg["event"])
            ):
                registry_refresh_queued = True

    async def _request_registry_refresh() -> None:
        nonlocal next_id, pending_registry_req_id, registry_refresh_queued
        if on_aliases is None:
            return
        if pending_registry_req_id is not None:
            registry_refresh_queued = True
            return
        req_id = next_id
        next_id += 1
        pending_registry_req_id = req_id
        await ws.send_json({"id": req_id, "type": "config/entity_registry/list"})

    if on_aliases is not None:
        list_id = next_id
        next_id += 1
        await ws.send_json({"id": list_id, "type": "config/entity_registry/list"})
        list_reply = await _await_result(list_id)
        if list_reply.get("success") and isinstance(list_reply.get("result"), list):
            await on_aliases(extract_entity_aliases(list_reply["result"]))
        else:
            logger.warning("config/entity_registry/list failed: %s", list_reply)

        registry_sub_id = next_id
        next_id += 1
        await ws.send_json(
            {
                "id": registry_sub_id,
                "type": "subscribe_events",
                "event_type": "entity_registry_updated",
            }
        )
        reg_reply = await _await_result(registry_sub_id)
        if not reg_reply.get("success", False):
            logger.warning(
                "subscribe_events(entity_registry_updated) failed: %s", reg_reply
            )
            registry_sub_id = None

    entities_sub_id = next_id
    next_id += 1
    await ws.send_json({"id": entities_sub_id, "type": "subscribe_entities"})
    sub_reply = await _await_result(entities_sub_id)
    if not sub_reply.get("success", False):
        raise RuntimeError(f"subscribe_entities failed: {sub_reply}")

    if registry_refresh_queued:
        registry_refresh_queued = False
        await _request_registry_refresh()

    first_event = True
    while not stop_event.is_set():
        try:
            msg = await asyncio.wait_for(ws.receive(), timeout=1.0)
        except asyncio.TimeoutError:
            continue

        if msg.type == text_msg_type:
            data = msg.json()
            msg_type = data.get("type")
            msg_id = data.get("id")
            if (
                msg_type == "event"
                and msg_id == entities_sub_id
                and isinstance(data.get("event"), dict)
            ):
                await on_event(data["event"], first_event)
                first_event = False
            elif (
                msg_type == "event"
                and registry_sub_id is not None
                and msg_id == registry_sub_id
                and isinstance(data.get("event"), dict)
            ):
                if _should_refresh_aliases(data["event"]):
                    await _request_registry_refresh()
            elif (
                msg_type == "result"
                and pending_registry_req_id is not None
                and msg_id == pending_registry_req_id
            ):
                pending_registry_req_id = None
                if (
                    data.get("success")
                    and isinstance(data.get("result"), list)
                    and on_aliases is not None
                ):
                    await on_aliases(extract_entity_aliases(data["result"]))
                else:
                    logger.warning("config/entity_registry/list refresh failed: %s", data)
                if registry_refresh_queued:
                    registry_refresh_queued = False
                    await _request_registry_refresh()
        elif msg.type in closed_msg_types:
            logger.warning("WebSocket closed/errored: %s", msg.type)
            break


async def run_websocket_loop(
    ws_url: str,
    token: str,
    on_event: Callable[[dict[str, Any], bool], Awaitable[None]],
    stop_event: asyncio.Event,
    on_aliases: Callable[[dict[str, tuple[str, ...]]], Awaitable[None]] | None = None,
    initial_backoff: float = 2.0,
    max_backoff: float = 60.0,
) -> None:
    """Connects to HA WebSocket, authenticates, subscribes to entities, and reconnects."""
    import aiohttp

    backoff = initial_backoff
    timeout = aiohttp.ClientTimeout(total=None, connect=30)

    while not stop_event.is_set():
        try:
            async with aiohttp.ClientSession(timeout=timeout) as session:
                async with session.ws_connect(ws_url, heartbeat=30.0) as ws:
                    logger.info("Connected to %s", ws_url)
                    await _drive_ws_session(
                        ws=ws,
                        token=token,
                        on_event=on_event,
                        stop_event=stop_event,
                        on_aliases=on_aliases,
                        text_msg_type=aiohttp.WSMsgType.TEXT,
                        closed_msg_types=(
                            aiohttp.WSMsgType.CLOSED,
                            aiohttp.WSMsgType.ERROR,
                        ),
                    )
                    backoff = initial_backoff
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.warning("WebSocket loop error (%s); retrying in %.0fs", exc, backoff)

        if stop_event.is_set():
            break
        try:
            await asyncio.wait_for(stop_event.wait(), timeout=backoff)
        except asyncio.TimeoutError:
            pass
        backoff = min(backoff * 2.0, max_backoff)
