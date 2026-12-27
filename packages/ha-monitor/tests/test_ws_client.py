"""Unit tests for Home Assistant WebSocket alias syncing and live refresh."""

from __future__ import annotations

import asyncio
import unittest
from typing import Any

from ha_monitor.ws_client import (
    _drive_ws_session,
    _should_refresh_aliases,
    extract_entity_aliases,
)


class _FakeMsg:
    def __init__(self, msg_type: str, payload: dict[str, Any] | None = None) -> None:
        self.type = msg_type
        self._payload = payload or {}

    def json(self) -> dict[str, Any]:
        return self._payload


class _FakeWebSocket:
    def __init__(
        self,
        initial_json: list[dict[str, Any]],
        stream_msgs: list[_FakeMsg],
        on_send: Any = None,
    ) -> None:
        self._initial_json = list(initial_json)
        self._stream_msgs = asyncio.Queue[_FakeMsg]()
        for msg in stream_msgs:
            self._stream_msgs.put_nowait(msg)
        self.sent: list[dict[str, Any]] = []
        self._on_send = on_send

    async def send_json(self, payload: dict[str, Any]) -> None:
        self.sent.append(payload)
        if self._on_send is not None:
            self._on_send(payload, self)

    async def receive_json(self) -> dict[str, Any]:
        return self._initial_json.pop(0)

    async def receive(self) -> _FakeMsg:
        return await self._stream_msgs.get()

    def push_msg(self, msg: _FakeMsg) -> None:
        self._stream_msgs.put_nowait(msg)


class WsClientTest(unittest.IsolatedAsyncioTestCase):
    def test_extract_entity_aliases(self) -> None:
        entries = [
            {
                "entity_id": "sensor.ct_1",
                "aliases": [None, "  Washer GFCI Power ", "Washer GFCI Power", "", "   ", "Breaker 23 Power"],
            },
            {"entity_id": "sensor.no_aliases", "aliases": [None]},
            {"entity_id": "sensor.empty_list", "aliases": []},
            {"entity_id": "", "aliases": ["ignored"]},
            {"entity_id": "sensor.bad_aliases", "aliases": "not-a-list"},
        ]
        self.assertEqual(
            extract_entity_aliases(entries),
            {"sensor.ct_1": ("Washer GFCI Power", "Breaker 23 Power")},
        )

    def test_should_refresh_aliases(self) -> None:
        self.assertTrue(_should_refresh_aliases({"data": {"action": "create"}}))
        self.assertTrue(_should_refresh_aliases({"data": {"action": "remove"}}))
        self.assertTrue(
            _should_refresh_aliases(
                {
                    "data": {
                        "action": "update",
                        "entity_id": "sensor.new",
                        "old_entity_id": "sensor.old",
                    }
                }
            )
        )
        self.assertTrue(
            _should_refresh_aliases(
                {"data": {"action": "update", "changes": {"aliases": ["a"]}}}
            )
        )
        self.assertTrue(
            _should_refresh_aliases(
                {"data": {"action": "update", "changes": {"entity_id": "sensor.b"}}}
            )
        )
        self.assertFalse(
            _should_refresh_aliases(
                {"data": {"action": "update", "changes": {"icon": "mdi:flash"}}}
            )
        )
        self.assertFalse(_should_refresh_aliases({"data": {"action": "unknown"}}))
        self.assertFalse(_should_refresh_aliases({}))

    async def test_drive_ws_session_syncs_refreshes_and_coalesces(self) -> None:
        seen_aliases: list[dict[str, tuple[str, ...]]] = []
        seen_events: list[tuple[dict[str, Any], bool]] = []
        refresh_req_ids: list[int] = []

        def on_send(payload: dict[str, Any], ws: _FakeWebSocket) -> None:
            if payload.get("type") == "config/entity_registry/list" and payload["id"] >= 4:
                refresh_req_ids.append(payload["id"])
                if len(refresh_req_ids) == 1:
                    # Queue a second alias update before returning the first refresh result.
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": 2,
                                "type": "event",
                                "event": {
                                    "data": {
                                        "action": "update",
                                        "changes": {"aliases": ["Second"]},
                                    }
                                },
                            },
                        )
                    )
                    # Also queue a third update while the first is still in flight; should coalesce.
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": 2,
                                "type": "event",
                                "event": {
                                    "data": {
                                        "action": "update",
                                        "changes": {"aliases": ["Third"]},
                                    }
                                },
                            },
                        )
                    )
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": payload["id"],
                                "type": "result",
                                "success": True,
                                "result": [
                                    {
                                        "entity_id": "sensor.ct_1",
                                        "aliases": [None, "Updated One"],
                                    }
                                ],
                            },
                        )
                    )
                elif len(refresh_req_ids) == 2:
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": payload["id"],
                                "type": "result",
                                "success": True,
                                "result": [
                                    {
                                        "entity_id": "sensor.ct_1",
                                        "aliases": [None, "Final Alias"],
                                    }
                                ],
                            },
                        )
                    )
                    ws.push_msg(_FakeMsg("CLOSED"))

        initial_json = [
            {"type": "auth_required"},
            {"type": "auth_ok"},
            {
                "id": 1,
                "type": "result",
                "success": True,
                "result": [
                    {
                        "entity_id": "sensor.ct_1",
                        "aliases": [None, "Washer GFCI Power", "Breaker 23 Power"],
                    }
                ],
            },
            {"id": 2, "type": "result", "success": True, "result": None},
            # Event arriving while awaiting subscribe_entities reply should trigger one post-startup refresh.
            {
                "id": 2,
                "type": "event",
                "event": {"data": {"action": "create"}},
            },
            {"id": 3, "type": "result", "success": True, "result": None},
        ]
        stream_msgs = [
            _FakeMsg("TEXT", {"id": 3, "type": "event", "event": {"a": {"sensor.ct_1": {}}}}),
            _FakeMsg("TEXT", {"id": 3, "type": "event", "event": {"c": {"sensor.ct_1": {}}}}),
            # Unrelated icon update must not trigger a refresh.
            _FakeMsg(
                "TEXT",
                {
                    "id": 2,
                    "type": "event",
                    "event": {"data": {"action": "update", "changes": {"icon": "mdi:zap"}}},
                },
            ),
        ]

        async def on_aliases(aliases: dict[str, tuple[str, ...]]) -> None:
            seen_aliases.append(aliases)

        async def on_event(ev: dict[str, Any], is_initial: bool) -> None:
            seen_events.append((ev, is_initial))

        ws = _FakeWebSocket(initial_json, stream_msgs, on_send=on_send)
        await _drive_ws_session(ws, "tok", on_event, asyncio.Event(), on_aliases=on_aliases)

        self.assertEqual(len(refresh_req_ids), 2)
        self.assertEqual(
            seen_aliases,
            [
                {"sensor.ct_1": ("Washer GFCI Power", "Breaker 23 Power")},
                {"sensor.ct_1": ("Updated One",)},
                {"sensor.ct_1": ("Final Alias",)},
            ],
        )
        self.assertEqual(
            seen_events,
            [
                ({"a": {"sensor.ct_1": {}}}, True),
                ({"c": {"sensor.ct_1": {}}}, False),
            ],
        )

    async def test_drive_ws_session_falls_back_when_registry_list_fails(self) -> None:
        seen_aliases: list[dict[str, tuple[str, ...]]] = []
        seen_events: list[tuple[dict[str, Any], bool]] = []

        initial_json = [
            {"type": "auth_required"},
            {"type": "auth_ok"},
            {"id": 1, "type": "result", "success": False, "error": {"code": "unauthorized"}},
            {"id": 2, "type": "result", "success": True, "result": None},
            {"id": 3, "type": "result", "success": True, "result": None},
        ]
        stream_msgs = [
            _FakeMsg("TEXT", {"id": 3, "type": "event", "event": {"a": {"sensor.x": {}}}}),
            _FakeMsg("CLOSED"),
        ]

        async def on_aliases(aliases: dict[str, tuple[str, ...]]) -> None:
            seen_aliases.append(aliases)

        async def on_event(ev: dict[str, Any], is_initial: bool) -> None:
            seen_events.append((ev, is_initial))

        ws = _FakeWebSocket(initial_json, stream_msgs)
        await _drive_ws_session(ws, "tok", on_event, asyncio.Event(), on_aliases=on_aliases)

        self.assertEqual(seen_aliases, [])
        self.assertEqual(seen_events, [({"a": {"sensor.x": {}}}, True)])


if __name__ == "__main__":
    unittest.main()
