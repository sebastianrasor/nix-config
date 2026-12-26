"""Home Assistant outbound WebSocket client using subscribe_entities."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable
import logging
from typing import Any

import aiohttp

logger = logging.getLogger(__name__)


async def run_websocket_loop(
    ws_url: str,
    token: str,
    on_event: Callable[[dict[str, Any], bool], Awaitable[None]],
    stop_event: asyncio.Event,
    initial_backoff: float = 2.0,
    max_backoff: float = 60.0,
) -> None:
    """Connects to HA WebSocket, authenticates, subscribes to entities, and reconnects."""
    backoff = initial_backoff
    timeout = aiohttp.ClientTimeout(total=None, connect=30)

    while not stop_event.is_set():
        try:
            async with aiohttp.ClientSession(timeout=timeout) as session:
                async with session.ws_connect(ws_url, heartbeat=30.0) as ws:
                    auth_prompt = await ws.receive_json()
                    if auth_prompt.get("type") != "auth_required":
                        raise RuntimeError(f"Unexpected greeting: {auth_prompt}")

                    await ws.send_json({"type": "auth", "access_token": token})
                    auth_reply = await ws.receive_json()
                    if auth_reply.get("type") != "auth_ok":
                        raise RuntimeError(f"WebSocket auth failed: {auth_reply}")

                    await ws.send_json({"id": 1, "type": "subscribe_entities"})
                    sub_reply = await ws.receive_json()
                    if not sub_reply.get("success", False):
                        raise RuntimeError(f"subscribe_entities failed: {sub_reply}")

                    logger.info("Connected and subscribed to %s", ws_url)
                    backoff = initial_backoff
                    first_event = True

                    while not stop_event.is_set():
                        try:
                            msg = await asyncio.wait_for(ws.receive(), timeout=1.0)
                        except asyncio.TimeoutError:
                            continue

                        if msg.type == aiohttp.WSMsgType.TEXT:
                            data = msg.json()
                            if data.get("type") == "event" and isinstance(
                                data.get("event"), dict
                            ):
                                await on_event(data["event"], first_event)
                                first_event = False
                        elif msg.type in (
                            aiohttp.WSMsgType.CLOSED,
                            aiohttp.WSMsgType.ERROR,
                        ):
                            logger.warning("WebSocket closed/errored: %s", msg.type)
                            break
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
