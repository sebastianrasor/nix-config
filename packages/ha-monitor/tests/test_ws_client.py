"""Unit tests for Home Assistant WebSocket alias syncing and live refresh."""

from __future__ import annotations

import asyncio
import unittest
from typing import Any

from ha_monitor.ws_client import (
    _drive_ws_session,
    _should_refresh_aliases,
    extract_active_entity_ids,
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
    def test_extract_active_entity_ids(self) -> None:
        entries = [
            {"entity_id": "sensor.ct_1", "disabled_by": None},
            {"entity_id": "sensor.disabled", "disabled_by": "integration"},
            {"entity_id": "sensor.ct_1", "disabled_by": None},
            {"entity_id": "", "disabled_by": None},
            "not-a-dict",
            {"entity_id": "sensor.ct_2"},
            {"entity_id": "sensor.ct_3", "disabled_by": None},
        ]
        self.assertEqual(
            extract_active_entity_ids(entries),  # type: ignore[arg-type]
            ["sensor.ct_1", "sensor.ct_2", "sensor.ct_3"],
        )

    def test_extract_entity_aliases_list_and_dict(self) -> None:
        list_entries = [
            {
                "entity_id": "sensor.ct_1",
                "aliases": [
                    None,
                    "  Washer GFCI Power ",
                    "Washer GFCI Power",
                    "",
                    "   ",
                    "Breaker 23 Power",
                ],
            },
            {"entity_id": "sensor.no_aliases", "aliases": [None]},
            {"entity_id": "sensor.empty_list", "aliases": []},
            {"entity_id": "", "aliases": ["ignored"]},
            {"entity_id": "sensor.bad_aliases", "aliases": "not-a-list"},
        ]
        self.assertEqual(
            extract_entity_aliases(list_entries),
            {"sensor.ct_1": ("Washer GFCI Power", "Breaker 23 Power")},
        )

        dict_entries = {
            "sensor.ct_1": {
                "entity_id": "sensor.ct_1",
                "aliases": [None, "Washer GFCI Power", "Breaker 23 Power"],
            },
            # Falls back to dict key when entity_id field is absent.
            "sensor.ct_2": {
                "aliases": [None, " Microwave Power ", "Microwave Power"],
            },
            "sensor.missing": None,
            "sensor.empty": {"entity_id": "sensor.empty", "aliases": [None]},
        }
        self.assertEqual(
            extract_entity_aliases(dict_entries),
            {
                "sensor.ct_1": ("Washer GFCI Power", "Breaker 23 Power"),
                "sensor.ct_2": ("Microwave Power",),
            },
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
        refresh_list_ids: list[int] = []
        refresh_batch_calls: list[list[str]] = []

        partial_list = [
            {"entity_id": "sensor.ct_1", "disabled_by": None},
            {"entity_id": "sensor.disabled", "disabled_by": "user"},
            {"entity_id": "sensor.ct_2", "disabled_by": None},
            {"entity_id": "sensor.ct_3", "disabled_by": None},
        ]

        # On startup: id=1 list, id=2 get_entries([ct_1, ct_2]), id=3 get_entries([ct_3]),
        # id=4 subscribe_events, id=5 subscribe_entities.
        registry_sub_id = 4
        entities_sub_id = 5

        def on_send(payload: dict[str, Any], ws: _FakeWebSocket) -> None:
            msg_type = payload.get("type")
            msg_id = payload.get("id", 0)
            if msg_type == "config/entity_registry/list" and msg_id >= 6:
                refresh_list_ids.append(msg_id)
                if len(refresh_list_ids) == 1:
                    # Queue two more alias updates mid-refresh; should coalesce into one follow-up refresh.
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": registry_sub_id,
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
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": registry_sub_id,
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
                            "id": msg_id,
                            "type": "result",
                            "success": True,
                            "result": partial_list,
                        },
                    )
                )
            elif msg_type == "config/entity_registry/get_entries" and msg_id >= 6:
                entity_ids = list(payload["entity_ids"])
                refresh_batch_calls.append(entity_ids)
                if len(refresh_list_ids) == 1:
                    alias_map = {
                        "sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": [None, "Updated One"]},
                        "sensor.ct_2": {"entity_id": "sensor.ct_2", "aliases": [None, "Updated Two"]},
                        "sensor.ct_3": None,
                    }
                else:
                    alias_map = {
                        "sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": [None, "Final Alias"]},
                        "sensor.ct_2": {"entity_id": "sensor.ct_2", "aliases": [None]},
                        "sensor.ct_3": {"entity_id": "sensor.ct_3", "aliases": [None, "Final Three"]},
                    }
                ws.push_msg(
                    _FakeMsg(
                        "TEXT",
                        {
                            "id": msg_id,
                            "type": "result",
                            "success": True,
                            "result": {eid: alias_map[eid] for eid in entity_ids},
                        },
                    )
                )
                if len(refresh_list_ids) == 2 and entity_ids == ["sensor.ct_3"]:
                    ws.push_msg(_FakeMsg("CLOSED"))

        initial_json = [
            {"type": "auth_required"},
            {"type": "auth_ok"},
            {"id": 1, "type": "result", "success": True, "result": partial_list},
            {
                "id": 2,
                "type": "result",
                "success": True,
                "result": {
                    "sensor.ct_1": {
                        "entity_id": "sensor.ct_1",
                        "aliases": [None, "Washer GFCI Power", "Breaker 23 Power"],
                    },
                    "sensor.ct_2": {
                        "entity_id": "sensor.ct_2",
                        "aliases": [None, "Microwave Power"],
                    },
                },
            },
            {
                "id": 3,
                "type": "result",
                "success": True,
                "result": {
                    "sensor.ct_3": {
                        "entity_id": "sensor.ct_3",
                        "aliases": [None, "Fridge Power"],
                    },
                },
            },
            {"id": registry_sub_id, "type": "result", "success": True, "result": None},
            # Event arriving while awaiting subscribe_entities reply triggers one post-startup refresh.
            {
                "id": registry_sub_id,
                "type": "event",
                "event": {"data": {"action": "create"}},
            },
            {"id": entities_sub_id, "type": "result", "success": True, "result": None},
        ]
        stream_msgs = [
            _FakeMsg("TEXT", {"id": entities_sub_id, "type": "event", "event": {"a": {"sensor.ct_1": {}}}}),
            _FakeMsg("TEXT", {"id": entities_sub_id, "type": "event", "event": {"c": {"sensor.ct_1": {}}}}),
            # Unrelated icon update must not trigger a refresh.
            _FakeMsg(
                "TEXT",
                {
                    "id": registry_sub_id,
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
        await _drive_ws_session(
            ws,
            "tok",
            on_event,
            asyncio.Event(),
            on_aliases=on_aliases,
            batch_size=2,
        )

        startup_batches = [
            msg["entity_ids"]
            for msg in ws.sent
            if msg.get("type") == "config/entity_registry/get_entries" and msg["id"] < 6
        ]
        self.assertEqual(startup_batches, [["sensor.ct_1", "sensor.ct_2"], ["sensor.ct_3"]])
        self.assertEqual(len(refresh_list_ids), 2)
        self.assertEqual(
            refresh_batch_calls,
            [
                ["sensor.ct_1", "sensor.ct_2"],
                ["sensor.ct_3"],
                ["sensor.ct_1", "sensor.ct_2"],
                ["sensor.ct_3"],
            ],
        )
        self.assertEqual(
            seen_aliases,
            [
                {
                    "sensor.ct_1": ("Washer GFCI Power", "Breaker 23 Power"),
                    "sensor.ct_2": ("Microwave Power",),
                    "sensor.ct_3": ("Fridge Power",),
                },
                {
                    "sensor.ct_1": ("Updated One",),
                    "sensor.ct_2": ("Updated Two",),
                },
                {
                    "sensor.ct_1": ("Final Alias",),
                    "sensor.ct_3": ("Final Three",),
                },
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

    async def test_drive_ws_session_skips_partial_aliases_when_get_entries_fails(self) -> None:
        seen_aliases: list[dict[str, tuple[str, ...]]] = []
        seen_events: list[tuple[dict[str, Any], bool]] = []

        partial_list = [
            {"entity_id": "sensor.ct_1", "disabled_by": None},
            {"entity_id": "sensor.ct_2", "disabled_by": None},
        ]
        # Startup: id=1 list, id=2 batch 1 (ok), id=3 batch 2 (fails) -> must NOT invoke on_aliases.
        # Then id=4 subscribe_events, id=5 subscribe_entities.
        initial_json = [
            {"type": "auth_required"},
            {"type": "auth_ok"},
            {"id": 1, "type": "result", "success": True, "result": partial_list},
            {
                "id": 2,
                "type": "result",
                "success": True,
                "result": {
                    "sensor.ct_1": {"entity_id": "sensor.ct_1", "aliases": [None, "Partial"]},
                },
            },
            {"id": 3, "type": "result", "success": False, "error": {"code": "unknown_command"}},
            {"id": 4, "type": "result", "success": True, "result": None},
            {"id": 5, "type": "result", "success": True, "result": None},
        ]
        stream_msgs = [
            _FakeMsg("TEXT", {"id": 5, "type": "event", "event": {"a": {"sensor.ct_1": {}}}}),
            # Trigger live refresh where batch 1 succeeds and batch 2 fails -> must NOT invoke on_aliases.
            _FakeMsg(
                "TEXT",
                {
                    "id": 4,
                    "type": "event",
                    "event": {"data": {"action": "update", "changes": {"aliases": ["x"]}}},
                },
            ),
        ]

        def on_send(payload: dict[str, Any], ws: _FakeWebSocket) -> None:
            msg_id = payload.get("id", 0)
            if payload.get("type") == "config/entity_registry/list" and msg_id >= 6:
                ws.push_msg(
                    _FakeMsg(
                        "TEXT",
                        {"id": msg_id, "type": "result", "success": True, "result": partial_list},
                    )
                )
            elif payload.get("type") == "config/entity_registry/get_entries" and msg_id >= 6:
                if payload["entity_ids"] == ["sensor.ct_1"]:
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": msg_id,
                                "type": "result",
                                "success": True,
                                "result": {
                                    "sensor.ct_1": {
                                        "entity_id": "sensor.ct_1",
                                        "aliases": [None, "Partial Refresh"],
                                    }
                                },
                            },
                        )
                    )
                else:
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {
                                "id": msg_id,
                                "type": "result",
                                "success": False,
                                "error": {"code": "failed"},
                            },
                        )
                    )
                    ws.push_msg(
                        _FakeMsg(
                            "TEXT",
                            {"id": 5, "type": "event", "event": {"c": {"sensor.ct_1": {}}}},
                        )
                    )
                    ws.push_msg(_FakeMsg("CLOSED"))

        async def on_aliases(aliases: dict[str, tuple[str, ...]]) -> None:
            seen_aliases.append(aliases)

        async def on_event(ev: dict[str, Any], is_initial: bool) -> None:
            seen_events.append((ev, is_initial))

        ws = _FakeWebSocket(initial_json, stream_msgs, on_send=on_send)
        await _drive_ws_session(
            ws,
            "tok",
            on_event,
            asyncio.Event(),
            on_aliases=on_aliases,
            batch_size=1,
        )

        self.assertEqual(seen_aliases, [])
        self.assertEqual(
            seen_events,
            [
                ({"a": {"sensor.ct_1": {}}}, True),
                ({"c": {"sensor.ct_1": {}}}, False),
            ],
        )


if __name__ == "__main__":
    unittest.main()
